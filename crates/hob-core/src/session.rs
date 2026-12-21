//! [`Session`]: what a frontend saves to restore on the next start.

use std::collections::BTreeMap;
use std::collections::hash_map::RandomState;
use std::fmt;
use std::fs;
use std::hash::{BuildHasher, Hasher};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use kettle_ui::{FrozenIsland, Image, ImageData, ImageKey};
use serde::de::Error as _;
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::{Ending, Level, LogRecord};

mod v3;

/// The version of the session file format. Bump it on incompatible changes.
/// Version 1 had no log records, and `blocks` instead of `scrollback`;
/// version 2 had no images; version 3 had blocks instead of records.
const VERSION: u32 = 4;

/// How long after a text record's first print later prints of its command
/// may still be added to it (see [`Session::push`]).
const MERGE_WINDOW: Duration = Duration::from_secs(60);

/// A frontend's state worth keeping across restarts: the prompt history,
/// the scrollback, and the name of the program that saved it. Saved as JSON,
/// without ephemeral log records.
///
/// The scrollback is a list of [`Record`]s, in the order things happened;
/// the records of a command are tied together by its [`CommandId`].
///
/// Images are saved once each, in a table by [`ImageKey`] at the end of the
/// file, and islands refer to them by key. Linked images
/// ([`Image::linked`]) are saved as their path and key: they're read from
/// the file again when loaded, if it hasn't changed. Ephemeral images
/// ([`Image::ephemeral`]) aren't saved, nor their paths. Images restored
/// without data show only their alt text.
#[derive(Default, Serialize, Deserialize)]
pub struct Session {
    /// The name of the program that saved it, as
    /// [`Interpreter::name`](crate::Interpreter::name) gives it. `None` in
    /// files saved before the name was (all by hob).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Entered command lines, oldest first.
    pub history: Vec<String>,
    /// The scrollback, oldest first. Add to it with [`push`](Self::push).
    #[serde(serialize_with = "skip_ephemeral")]
    pub scrollback: Vec<Record>,
}

/// Identifies a command in a session: random, so that IDs from different
/// runs don't clash, and removing a command leaves no gap. Saved as 16 hex
/// digits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CommandId(u64);

impl CommandId {
    /// A new random ID.
    pub fn random() -> CommandId {
        // Each `RandomState` has new random keys, so the hash of anything
        // is random; the counter is only there to hash something.
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
        CommandId(hasher.finish())
    }
}

impl fmt::Display for CommandId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:016x}", self.0)
    }
}

impl FromStr for CommandId {
    type Err = std::num::ParseIntError;

    /// Parses hex digits, as [`Display`](fmt::Display) writes them.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        u64::from_str_radix(s, 16).map(CommandId)
    }
}

impl Serialize for CommandId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for CommandId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        s.parse().map_err(D::Error::custom)
    }
}

/// Something that happened, in the scrollback.
pub struct Record {
    /// When it happened.
    pub time: SystemTime,
    /// The command it's from; `None` for a notice, e.g. an error of the
    /// frontend itself.
    pub command: Option<CommandId>,
    /// What happened.
    pub content: Content,
}

/// What a [`Record`] says happened.
pub enum Content {
    /// A command started; it says how it ended, once it has.
    Start(Start),
    /// A command printed messages, one or more in a row.
    Text(Vec<String>),
    /// A log record, e.g. from [`Context::error`](crate::Context::error).
    /// Its time is the record's.
    Log(LogRecord),
    /// An island, frozen (live islands are saved as they were).
    Island {
        /// The island.
        island: FrozenIsland,
        /// When the user submitted or cancelled it, if it was live.
        closed: Option<SystemTime>,
    },
    /// A saved record that couldn't be read, e.g. an island saved by a newer
    /// version. It's saved back unchanged, so it isn't lost.
    Unreadable {
        /// Why it couldn't be read.
        error: String,
        /// The record as saved, without its time and command.
        raw: serde_json::Map<String, serde_json::Value>,
    },
}

/// A command's start, and how it ended.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Start {
    /// The command line as entered.
    pub line: String,
    /// The working directory it started in. `None` in files saved before
    /// it was. Saved lossily if it isn't UTF-8.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "lossy_path"
    )]
    pub cwd: Option<PathBuf>,
    /// When it finished, if it has.
    #[serde(default, skip_serializing_if = "Option::is_none", with = "millis_opt")]
    pub finished: Option<SystemTime>,
    /// How it ended, if known: `None` if it hasn't, or for older files.
    /// Commands still running when the session is saved should be saved as
    /// [`Ending::Interrupted`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ending: Option<Ending>,
    /// Whether some of its records were dropped to keep the session small
    /// (see [`Trim`](crate::Trim)).
    #[serde(default, skip_serializing_if = "is_false")]
    pub trimmed: bool,
}

fn is_false(b: &bool) -> bool {
    !b
}

fn lossy_path<S: Serializer>(path: &Option<PathBuf>, serializer: S) -> Result<S::Ok, S::Error> {
    match path {
        Some(path) => serializer.serialize_str(&path.to_string_lossy()),
        None => serializer.serialize_none(),
    }
}

/// Milliseconds since the Unix epoch; earlier times are saved as 0.
fn to_millis(time: SystemTime) -> u64 {
    let since = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
}

fn from_millis(millis: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_millis(millis)
}

/// Optional times as milliseconds since the Unix epoch.
mod millis_opt {
    use super::*;

    pub(super) fn serialize<S: Serializer>(
        time: &Option<SystemTime>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        time.map(to_millis).serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<SystemTime>, D::Error> {
        Ok(Option::<u64>::deserialize(deserializer)?.map(from_millis))
    }
}

/// A log record as saved in a [`Record`], without its time.
#[derive(Serialize, Deserialize)]
struct LogRepr<L, S> {
    level: L,
    message: S,
    target: S,
}

impl Record {
    /// A record of something that happened now.
    pub fn now(command: Option<CommandId>, content: Content) -> Record {
        Record {
            time: SystemTime::now(),
            command,
            content,
        }
    }
}

impl Serialize for Record {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("time", &to_millis(self.time))?;
        if let Some(command) = &self.command {
            map.serialize_entry("command", command)?;
        }
        match &self.content {
            Content::Start(start) => map.serialize_entry("start", start)?,
            Content::Text(texts) => map.serialize_entry("text", texts)?,
            Content::Log(record) => map.serialize_entry(
                "log",
                &LogRepr {
                    level: record.level,
                    message: &record.message,
                    target: &record.target,
                },
            )?,
            Content::Island { island, closed } => {
                map.serialize_entry("island", &island.map_images(saved_image))?;
                if let Some(closed) = closed {
                    map.serialize_entry("closed", &to_millis(*closed))?;
                }
            }
            Content::Unreadable { raw, .. } => {
                for (key, value) in raw {
                    map.serialize_entry(key, value)?;
                }
            }
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for Record {
    /// A record whose content can't be read becomes
    /// [`Content::Unreadable`] instead of failing the whole session.
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut raw = serde_json::Map::deserialize(deserializer)?;
        let time = raw
            .remove("time")
            .ok_or_else(|| D::Error::missing_field("time"))?;
        let time = from_millis(serde_json::from_value(time).map_err(D::Error::custom)?);
        let command = match raw.remove("command") {
            Some(command) => Some(serde_json::from_value(command).map_err(D::Error::custom)?),
            None => None,
        };
        let content = match read_content(&raw) {
            Ok(Content::Log(mut record)) => {
                record.time = time;
                Content::Log(record)
            }
            Ok(content) => content,
            Err(error) => Content::Unreadable { error, raw },
        };
        Ok(Record {
            time,
            command,
            content,
        })
    }
}

/// The content of a saved record, without its time and command.
fn read_content(raw: &serde_json::Map<String, serde_json::Value>) -> Result<Content, String> {
    let error = |e: serde_json::Error| e.to_string();
    if let Some(start) = raw.get("start") {
        return Ok(Content::Start(Start::deserialize(start).map_err(error)?));
    }
    if let Some(text) = raw.get("text") {
        return Ok(Content::Text(Vec::deserialize(text).map_err(error)?));
    }
    if let Some(log) = raw.get("log") {
        let LogRepr {
            level,
            message,
            target,
        } = LogRepr::<Level, String>::deserialize(log).map_err(error)?;
        // Its time is set to the record's.
        let mut record = LogRecord::new(level, target, message);
        record.ephemeral = false;
        return Ok(Content::Log(record));
    }
    if let Some(island) = raw.get("island") {
        let island = FrozenIsland::deserialize(island).map_err(error)?;
        let closed = match raw.get("closed") {
            Some(closed) => Some(from_millis(u64::deserialize(closed).map_err(error)?)),
            None => None,
        };
        return Ok(Content::Island { island, closed });
    }
    Err("unknown kind of record".to_owned())
}

/// An image as saved in an island: without data, which is saved in the
/// table (or not saved, if it's linked), and without the path if it's
/// ephemeral.
fn saved_image(image: &Image) -> Image {
    let image = image.without_data();
    if image.is_ephemeral() {
        image.without_path()
    } else {
        image
    }
}

/// Things that may be left out when saving.
pub(crate) trait Ephemeral {
    fn is_ephemeral(&self) -> bool;
}

impl Ephemeral for Record {
    fn is_ephemeral(&self) -> bool {
        matches!(&self.content, Content::Log(record) if record.ephemeral)
    }
}

/// Serializes the items that aren't ephemeral.
fn skip_ephemeral<S: Serializer, T: Serialize + Ephemeral>(
    items: &[T],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_seq(items.iter().filter(|item| !item.is_ephemeral()))
}

/// The file contents: the session, tagged with the format version, and the
/// images.
#[derive(Serialize)]
struct FileRef<'a> {
    version: u32,
    #[serde(flatten)]
    session: &'a Session,
    images: BTreeMap<ImageKey, ImageData>,
}

#[derive(Deserialize)]
struct Header {
    version: u32,
}

#[derive(Deserialize)]
struct File {
    #[serde(flatten)]
    session: Session,
    #[serde(default)]
    images: BTreeMap<ImageKey, ImageData>,
}

impl Session {
    /// Adds a record to the scrollback. Text is added to the last record
    /// instead if that's text of the same command, less than a minute
    /// older, so a chatty command doesn't make a record for every print.
    pub fn push(&mut self, record: Record) {
        if let (Some(last), Content::Text(texts)) = (self.scrollback.last_mut(), &record.content)
            && let Content::Text(last_texts) = &mut last.content
            && last.command.is_some()
            && last.command == record.command
            && (record.time.duration_since(last.time)).is_ok_and(|age| age < MERGE_WINDOW)
        {
            last_texts.extend(texts.iter().cloned());
            return;
        }
        self.scrollback.push(record);
    }

    /// Reads a saved session. Returns `None` if there is no file. Files from
    /// older versions are converted.
    pub fn load(path: &Path) -> Result<Option<Session>, SessionError> {
        let json = match fs::read_to_string(path) {
            Ok(json) => json,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(SessionError::Io(e)),
        };
        // Check the version first, so a newer format isn't misreported as
        // a broken file.
        let Header { version } = serde_json::from_str(&json).map_err(SessionError::Format)?;
        let session = match version {
            1..=3 => {
                // Older files have no times: the file's is the best guess.
                let modified = fs::metadata(path).and_then(|m| m.modified());
                let time = modified.unwrap_or_else(|_| SystemTime::now());
                v3::load(&json, version, time).map_err(SessionError::Format)?
            }
            VERSION => {
                let File {
                    mut session,
                    images,
                } = serde_json::from_str(&json).map_err(SessionError::Format)?;
                session.attach_images(&images);
                session
            }
            _ => return Err(SessionError::Version(version)),
        };
        Ok(Some(session))
    }

    /// Saves the session, creating the directory if needed. The file is
    /// replaced atomically, so a crash can't leave it half-written.
    pub fn save(&self, path: &Path) -> Result<(), SessionError> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(SessionError::Io)?;
        }
        let file = FileRef {
            version: VERSION,
            session: self,
            images: self.image_table(),
        };
        let json = serde_json::to_string_pretty(&file).map_err(SessionError::Format)?;
        let tmp = tmp_path(path);
        let write = || -> io::Result<()> {
            let mut f = fs::File::create(&tmp)?;
            f.write_all(json.as_bytes())?;
            f.sync_all()?;
            fs::rename(&tmp, path)
        };
        write().map_err(|e| {
            let _ = fs::remove_file(&tmp);
            SessionError::Io(e)
        })
    }

    /// The data of the islands' images that are saved with their data.
    fn image_table(&self) -> BTreeMap<ImageKey, ImageData> {
        (self.scrollback.iter())
            .filter_map(|record| match &record.content {
                Content::Island { island, .. } => Some(island.images()),
                _ => None,
            })
            .flatten()
            .filter(|image| !image.is_ephemeral() && !image.is_linked())
            .filter_map(|image| Some((image.key(), image.data()?.clone())))
            .collect()
    }

    /// Gives the loaded islands' images their data from the table, or for
    /// linked images, from their files if unchanged. Images of unreadable
    /// islands get it inline from the table, so it's saved with them.
    fn attach_images(&mut self, images: &BTreeMap<ImageKey, ImageData>) {
        for record in &mut self.scrollback {
            match &mut record.content {
                Content::Island { island, .. } => {
                    *island = island.map_images(|image| match images.get(&image.key()) {
                        Some(data) => image.with_data(data.clone()),
                        None if image.is_linked() => {
                            image.reread().unwrap_or_else(|_| image.clone())
                        }
                        None => image.clone(),
                    });
                }
                Content::Unreadable { raw, .. } => {
                    if let Some(island) = raw.get_mut("island") {
                        attach_raw_images(island, images);
                    }
                }
                Content::Start(_) | Content::Text(_) | Content::Log(_) => {}
            }
        }
    }
}

/// Puts image data into the images of an island that can't be read, as far
/// as they can be found: objects in its named state with a known `key`.
fn attach_raw_images(raw: &mut serde_json::Value, images: &BTreeMap<ImageKey, ImageData>) {
    let Some(state) = raw.get_mut("state").and_then(|s| s.as_object_mut()) else {
        return;
    };
    for value in state.values_mut() {
        let Some(image) = value.as_object_mut() else {
            continue;
        };
        let key = image.get("key").and_then(|k| k.as_str()?.parse().ok());
        let data = key.and_then(|key: ImageKey| serde_json::to_value(images.get(&key)?).ok());
        if let Some(serde_json::Value::Object(data)) = data {
            for (k, v) in data {
                image.entry(k).or_insert(v);
            }
        }
    }
}

/// Where [`Session::save`] writes before renaming: next to `path`, so the
/// rename stays on one file system.
fn tmp_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_owned();
    name.push(".tmp");
    path.with_file_name(name)
}

/// Why a session couldn't be loaded or saved.
#[derive(Debug)]
#[non_exhaustive]
pub enum SessionError {
    /// Reading or writing the file failed.
    Io(io::Error),
    /// The file isn't a valid session.
    Format(serde_json::Error),
    /// The file is from an unsupported version of the format.
    Version(u32),
}

impl fmt::Display for SessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SessionError::Io(e) => write!(f, "{e}"),
            SessionError::Format(e) => write!(f, "invalid session file: {e}"),
            SessionError::Version(v) => write!(
                f,
                "session file has format version {v}, but only up to {VERSION} is supported"
            ),
        }
    }
}

impl std::error::Error for SessionError {}

#[cfg(test)]
mod tests {
    use kettle_ui::IslandBuilder;
    use kettle_ui::widget::*;

    use super::*;
    use crate::Level;

    /// A fresh directory for one test.
    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hob-test-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    /// A time `secs` seconds after an arbitrary start, in whole
    /// milliseconds, so it's saved exactly.
    fn at(secs: u64) -> SystemTime {
        from_millis(1_700_000_000_000 + secs * 1000)
    }

    fn record(time: u64, command: CommandId, content: Content) -> Record {
        Record {
            time: at(time),
            command: Some(command),
            content,
        }
    }

    impl From<FrozenIsland> for Content {
        fn from(island: FrozenIsland) -> Content {
            Content::Island {
                island,
                closed: None,
            }
        }
    }

    fn form() -> FrozenIsland {
        let mut b = IslandBuilder::new(text_field("name", ""));
        b.set_text("name", "Ada");
        b.freeze().unwrap()
    }

    fn start(line: &str) -> Content {
        Content::Start(Start {
            line: line.into(),
            ..Start::default()
        })
    }

    /// A session with one command, `contact`, which shows an island.
    fn session() -> (Session, CommandId) {
        let id = CommandId::random();
        let start = Start {
            line: "contact".into(),
            cwd: Some("/home/ada".into()),
            finished: Some(at(5)),
            ending: Some(Ending::Succeeded),
            trimmed: false,
        };
        let session = Session {
            name: Some("kettle".into()),
            history: vec!["contact".into()],
            scrollback: vec![
                record(0, id, Content::Start(start)),
                record(
                    1,
                    id,
                    Content::Island {
                        island: form(),
                        closed: Some(at(4)),
                    },
                ),
                record(4, id, Content::Text(vec!["done".into()])),
            ],
        };
        (session, id)
    }

    /// Saves `session` to `path`, and reads it back as JSON.
    fn save_json(session: &Session, path: &Path) -> serde_json::Value {
        session.save(path).unwrap();
        serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
    }

    #[test]
    fn saves_and_loads() {
        let path = temp_dir("roundtrip").join("sub/session.json");
        let (mut s, id) = session();
        let notice = LogRecord::new(Level::Warn, "hob_gui", "careful");
        s.scrollback.push(Record {
            time: at(6),
            command: None,
            content: Content::Log(notice),
        });
        let json = save_json(&s, &path);
        assert_eq!(json["version"], 4);
        assert_eq!(json["scrollback"][0]["command"], id.to_string());
        assert_eq!(json["scrollback"][0]["time"], 1_700_000_000_000u64);
        assert_eq!(json["scrollback"][1]["closed"], 1_700_000_004_000u64);
        assert!(json["scrollback"][3].get("command").is_none());
        assert!(json["scrollback"][3]["log"].get("time").is_none());
        assert!(!tmp_path(&path).exists());

        let loaded = Session::load(&path).unwrap().unwrap();
        assert_eq!(loaded.name.as_deref(), Some("kettle"));
        assert_eq!(loaded.history, ["contact"]);
        let [start, island, text, notice] = &loaded.scrollback[..] else {
            panic!("expected four records");
        };
        assert_eq!((start.time, start.command), (at(0), Some(id)));
        let Content::Start(start) = &start.content else {
            panic!("expected a start");
        };
        assert_eq!(start, &session().0.scrollback[0].content.as_start());
        let Content::Island { island, closed } = &island.content else {
            panic!("expected an island");
        };
        assert_eq!(island.fields().text("name"), "Ada");
        assert_eq!(*closed, Some(at(4)));
        assert!(matches!(&text.content, Content::Text(t) if t == &["done"]));
        assert_eq!(notice.command, None);
        let Content::Log(log) = &notice.content else {
            panic!("expected a log record");
        };
        assert_eq!((log.level, &*log.message), (Level::Warn, "careful"));
        assert_eq!(log.time, at(6));
        assert!(!log.ephemeral);
    }

    impl Content {
        fn as_start(&self) -> Start {
            match self {
                Content::Start(start) => start.clone(),
                _ => panic!("expected a start"),
            }
        }
    }

    #[test]
    fn command_ids_are_random_hex() {
        let (a, b) = (CommandId::random(), CommandId::random());
        assert_ne!(a, b);
        assert_eq!(a.to_string().len(), 16);
        assert_eq!(a.to_string().parse(), Ok(a));
        assert_eq!(CommandId(0xab).to_string(), "00000000000000ab");
    }

    #[test]
    fn prints_are_merged_for_a_minute() {
        let (a, b) = (CommandId::random(), CommandId::random());
        let text = |t: &str| Content::Text(vec![t.into()]);
        let mut s = Session::default();
        s.push(record(0, a, start("a")));
        s.push(record(1, a, text("1")));
        s.push(record(2, a, text("2")));
        // Another command's output in between.
        s.push(record(3, b, text("3")));
        s.push(record(4, a, text("4")));
        s.push(record(50, a, text("5")));
        // A minute after the record's first print, though not after the
        // latest.
        s.push(record(64, a, text("6")));
        s.push(record(66, a, text("7")));
        s.push(record(67, a, form().into()));
        s.push(record(68, a, text("8")));
        let texts: Vec<_> = (s.scrollback.iter())
            .map(|r| match &r.content {
                Content::Text(t) => t.join(","),
                Content::Start(_) => "start".into(),
                _ => "island".into(),
            })
            .collect();
        assert_eq!(texts, ["start", "1,2", "3", "4,5", "6,7", "island", "8"]);
        // Notices aren't merged.
        let mut s = Session::default();
        for t in ["1", "2"] {
            s.push(Record {
                time: at(0),
                command: None,
                content: text(t),
            });
        }
        assert_eq!(s.scrollback.len(), 2);
    }

    #[test]
    fn unreadable_records_are_kept_as_they_are() {
        let path = temp_dir("unreadable").join("session.json");
        let (s, _) = session();
        let mut json = save_json(&s, &path);
        let island = &mut json["scrollback"][1]["island"];
        island["fields"]["name"] = true.into();
        let broken = json["scrollback"][1].clone();
        let future = serde_json::json!({"time": 7, "command": "00000000000000ab", "sound": "beep"});
        json["scrollback"]
            .as_array_mut()
            .unwrap()
            .push(future.clone());
        fs::write(&path, json.to_string()).unwrap();

        let loaded = Session::load(&path).unwrap().unwrap();
        let Content::Unreadable { error, .. } = &loaded.scrollback[1].content else {
            panic!("expected an unreadable island");
        };
        assert!(error.contains("not a checkbox"), "{error}");
        assert!(matches!(&loaded.scrollback[2].content, Content::Text(_)));
        let last = loaded.scrollback.last().unwrap();
        assert_eq!(last.command, Some(CommandId(0xab)));
        let Content::Unreadable { error, .. } = &last.content else {
            panic!("expected an unreadable record");
        };
        assert_eq!(error, "unknown kind of record");

        let saved = save_json(&loaded, &path);
        assert_eq!(saved["scrollback"][1], broken);
        assert_eq!(saved["scrollback"][3], future);
    }

    #[test]
    fn records_without_a_time_are_an_error() {
        let path = temp_dir("timeless").join("session.json");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let json = r#"{"version": 4, "history": [], "scrollback": [{"text": ["hi"]}]}"#;
        fs::write(&path, json).unwrap();
        assert!(matches!(Session::load(&path), Err(SessionError::Format(_))));
    }

    #[test]
    fn ephemeral_records_are_not_saved() {
        let path = temp_dir("ephemeral").join("session.json");
        let (mut s, id) = session();
        let log = |level, message| LogRecord::new(level, "contact", message);
        s.scrollback = vec![
            record(0, id, Content::Log(log(Level::Error, "kept"))),
            record(1, id, Content::Log(log(Level::Debug, "dropped"))),
            record(
                2,
                id,
                Content::Log(log(Level::Error, "dropped").ephemeral()),
            ),
        ];
        s.save(&path).unwrap();
        let loaded = Session::load(&path).unwrap().unwrap();
        let [record] = &loaded.scrollback[..] else {
            panic!("expected one record");
        };
        assert!(matches!(&record.content, Content::Log(r) if r.message == "kept"));
    }

    fn red(shade: u8, alt: &str) -> Image {
        Image::from_rgba(2, 2, &[shade, 0, 0, 255].repeat(4), alt).unwrap()
    }

    fn image_island(images: &[(&str, Image)]) -> FrozenIsland {
        let names = images.iter().map(|(name, _)| image(name));
        let mut b = IslandBuilder::new(column(names));
        for (name, img) in images {
            b.set_state(name, img.clone());
        }
        b.freeze().unwrap()
    }

    /// A session of one command that shows `islands`.
    fn with_islands(islands: Vec<FrozenIsland>) -> Session {
        let id = CommandId::random();
        let mut s = Session::default();
        s.push(record(0, id, start("show")));
        for island in islands {
            s.push(record(1, id, island.into()));
        }
        s
    }

    /// Image named state of the island of a record.
    fn image_state(record: &Record, name: &str) -> Image {
        let Content::Island { island, .. } = &record.content else {
            panic!("expected an island");
        };
        match island.state(name) {
            Some(kettle_ui::Value::Image(image)) => image.clone(),
            other => panic!("not an image: {other:?}"),
        }
    }

    #[test]
    fn images_are_saved_once() {
        let path = temp_dir("images").join("session.json");
        let (a, b) = (red(10, "a"), red(20, "b"));
        let secret = red(30, "secret").ephemeral();
        let s = with_islands(vec![
            image_island(&[("x", a.clone()), ("y", b.clone()), ("z", secret)]),
            // The same image again, with another alt text.
            image_island(&[("x", red(10, "a again"))]),
        ]);
        let json = save_json(&s, &path);
        let table = json["images"].as_object().unwrap();
        assert_eq!(table.len(), 2);
        assert!(table.contains_key(&a.key().to_string()));
        let island = &json["scrollback"][1]["island"];
        assert_eq!(island["state"]["x"]["key"], a.key().to_string());
        assert!(island["state"]["x"].get("data").is_none());

        let loaded = Session::load(&path).unwrap().unwrap();
        let records = &loaded.scrollback;
        assert_eq!(image_state(&records[1], "x").data(), a.data());
        assert_eq!(image_state(&records[1], "y").data(), b.data());
        let secret = image_state(&records[1], "z");
        assert_eq!(secret.alt(), "secret");
        assert!(secret.data().is_none());
        let again = image_state(&records[2], "x");
        assert_eq!((again.alt(), again.data()), ("a again", a.data()));
    }

    #[test]
    fn linked_images_are_read_again_if_unchanged() {
        let dir = temp_dir("linked");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("session.json");
        let file = |name: &str, shade: u8| {
            let file = dir.join(name);
            fs::write(&file, red(shade, "").data().unwrap().bytes()).unwrap();
            Image::from_file(&file, name).unwrap().linked()
        };
        let (kept, changed) = (file("kept.png", 10), file("changed.png", 20));
        let s = with_islands(vec![image_island(&[("x", kept.clone()), ("y", changed)])]);
        let json = save_json(&s, &path);
        assert!(json["images"].as_object().unwrap().is_empty());
        let x = &json["scrollback"][1]["island"]["state"]["x"];
        assert_eq!(x["path"], dir.join("kept.png").to_str().unwrap());
        assert_eq!(x["linked"], true);

        file("changed.png", 30);
        let loaded = Session::load(&path).unwrap().unwrap();
        let x = image_state(&loaded.scrollback[1], "x");
        assert!(x.is_linked());
        assert_eq!(
            x.data().unwrap().bytes(),
            fs::read(kept.path().unwrap()).unwrap()
        );
        let y = image_state(&loaded.scrollback[1], "y");
        assert!(y.is_linked() && y.path().is_some() && y.data().is_none());
    }

    #[test]
    fn unreadable_islands_keep_their_images() {
        let path = temp_dir("unreadable-images").join("session.json");
        let a = red(10, "a");
        let s = with_islands(vec![image_island(&[("x", a.clone())])]);
        let mut json = save_json(&s, &path);
        json["scrollback"][1]["island"]["root"] = "unknown".into();
        fs::write(&path, json.to_string()).unwrap();

        let loaded = Session::load(&path).unwrap().unwrap();
        let Content::Unreadable { raw, .. } = &loaded.scrollback[1].content else {
            panic!("expected an unreadable island");
        };
        let data = serde_json::to_value(a.data().unwrap()).unwrap();
        assert_eq!(raw["island"]["state"]["x"]["data"], data["data"]);
    }

    #[test]
    fn version_1_is_converted() {
        let path = temp_dir("v1").join("session.json");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let v1 = r#"{"version": 1, "history": ["echo hi"],
            "blocks": [{"line": "echo hi", "entries": [{"text": "hi"}]}]}"#;
        fs::write(&path, v1).unwrap();
        let loaded = Session::load(&path).unwrap().unwrap();
        assert_eq!(loaded.history, ["echo hi"]);
        let [start, text] = &loaded.scrollback[..] else {
            panic!("expected two records");
        };
        assert_eq!(start.content.as_start().line, "echo hi");
        assert!(matches!(&text.content, Content::Text(t) if t == &["hi"]));
    }

    #[test]
    fn version_3_is_converted() {
        let path = temp_dir("v3").join("session.json");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let island = serde_json::to_value(image_island(&[("x", red(10, "a"))])).unwrap();
        let mut table = BTreeMap::new();
        table.insert(red(10, "a").key(), red(10, "a").data().unwrap().clone());
        let mut broken = island.clone();
        broken["root"] = "unknown".into();
        let log = serde_json::to_value(LogRecord::new(Level::Warn, "x", "careful")).unwrap();
        let v3 = serde_json::json!({
            "version": 3,
            "name": "kettle",
            "history": ["a", "b"],
            "scrollback": [
                {"block": {"line": "a", "entries": [
                    {"text": "1"}, {"text": "2"}, {"log": log}, {"island": island},
                ]}},
                {"notice": log},
                {"block": {"line": "b", "entries": [{"island": broken}], "interrupted": true}},
            ],
            "images": table,
        });
        fs::write(&path, v3.to_string()).unwrap();
        let modified = fs::metadata(&path).unwrap().modified().unwrap();

        let loaded = Session::load(&path).unwrap().unwrap();
        assert_eq!(loaded.name.as_deref(), Some("kettle"));
        let records = &loaded.scrollback;
        let kinds: Vec<_> = (records.iter())
            .map(|r| match &r.content {
                Content::Start(s) => format!("start {} {:?}", s.line, s.ending),
                Content::Text(t) => t.join(","),
                Content::Log(_) => "log".into(),
                Content::Island { .. } => "island".into(),
                Content::Unreadable { .. } => "unreadable".into(),
            })
            .collect();
        assert_eq!(
            kinds,
            [
                "start a None",
                "1,2",
                "log",
                "island",
                "log",
                "start b Some(Interrupted)",
                "unreadable"
            ]
        );
        let (a, b) = (records[0].command, records[5].command);
        assert!(a.is_some() && b.is_some() && a != b);
        assert!(records[..4].iter().all(|r| r.command == a));
        assert_eq!(records[4].command, None);
        assert_eq!(records[0].time, modified);
        assert_ne!(records[2].time, modified);
        assert!(image_state(&records[3], "x").data().is_some());
        let Content::Unreadable { raw, .. } = &records[6].content else {
            unreachable!()
        };
        assert!(raw["island"]["state"]["x"].get("data").is_some());
    }

    #[test]
    fn missing_file_is_no_session() {
        let path = temp_dir("missing").join("session.json");
        assert!(Session::load(&path).unwrap().is_none());
    }

    #[test]
    fn other_versions_and_garbage_are_errors() {
        let dir = temp_dir("bad");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("session.json");
        fs::write(&path, r#"{"version": 99, "whatever": true}"#).unwrap();
        assert!(matches!(
            Session::load(&path),
            Err(SessionError::Version(99))
        ));
        fs::write(&path, "not json").unwrap();
        assert!(matches!(Session::load(&path), Err(SessionError::Format(_))));
    }
}
