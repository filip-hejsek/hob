//! Reading session files of versions 1 to 3, which grouped the scrollback
//! into blocks, without times.

use std::collections::BTreeMap;
use std::time::SystemTime;

use kettle_ui::{ImageData, ImageKey};
use serde::Deserialize;

use super::{CommandId, Content, Record, Session, Start, read_content};
use crate::{Ending, LogRecord};

/// A version 1 file.
#[derive(Deserialize)]
struct FileV1 {
    history: Vec<String>,
    blocks: Vec<Block>,
}

/// A version 2 or 3 file.
#[derive(Deserialize)]
struct File {
    #[serde(default)]
    name: Option<String>,
    history: Vec<String>,
    scrollback: Vec<Item>,
    #[serde(default)]
    images: BTreeMap<ImageKey, ImageData>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Item {
    Block(Block),
    Notice(LogRecord),
}

#[derive(Deserialize)]
struct Block {
    line: String,
    entries: Vec<Entry>,
    #[serde(default)]
    interrupted: bool,
}

/// An entry, with islands not read yet, so that one that can't be read
/// doesn't fail the whole file.
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Entry {
    Text(String),
    Log(LogRecord),
    Island(serde_json::Value),
}

/// Reads a file of an older `version`, giving its records the time `time`,
/// except for log records, which have their own.
pub(super) fn load(json: &str, version: u32, time: SystemTime) -> serde_json::Result<Session> {
    let (name, history, items, images) = if version == 1 {
        let FileV1 { history, blocks } = serde_json::from_str(json)?;
        let items = blocks.into_iter().map(Item::Block).collect();
        (None, history, items, BTreeMap::new())
    } else {
        let file: File = serde_json::from_str(json)?;
        (file.name, file.history, file.scrollback, file.images)
    };
    let mut session = Session {
        name,
        history,
        scrollback: Vec::new(),
    };
    for item in items {
        match item {
            Item::Block(block) => {
                let command = Some(CommandId::random());
                let start = Start {
                    line: block.line,
                    ending: block.interrupted.then_some(Ending::Interrupted),
                    ..Start::default()
                };
                session.push(Record {
                    time,
                    command,
                    content: Content::Start(start),
                });
                for entry in block.entries {
                    let (time, content) = match entry {
                        Entry::Text(text) => (time, Content::Text(vec![text])),
                        Entry::Log(record) => (record.time, Content::Log(record)),
                        Entry::Island(island) => {
                            let mut raw = serde_json::Map::new();
                            raw.insert("island".to_owned(), island);
                            let content = match read_content(&raw) {
                                Ok(content) => content,
                                Err(error) => Content::Unreadable { error, raw },
                            };
                            (time, content)
                        }
                    };
                    session.push(Record {
                        time,
                        command,
                        content,
                    });
                }
            }
            Item::Notice(record) => session.push(Record {
                time: record.time,
                command: None,
                content: Content::Log(record),
            }),
        }
    }
    session.attach_images(&images);
    Ok(session)
}
