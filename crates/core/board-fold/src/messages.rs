use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    Event, Fold, NewTask, Op, Phase, Rejection, TaskId,
    access::{Actor, Can},
    blocks, prune_set,
    sim::{Mutation, mutated},
    tasks::{TaskOp, resolve},
};

id!(MessageId);

pub const FILE_BYTES: u64 = 4 * 1024 * 1024;
pub const FILES: usize = 10;
pub const LABEL_KEY: usize = 64;
pub const LABEL_VALUE: usize = 256;
pub const EMOJI: usize = 64;
pub const CHANNEL: usize = 2048;
pub const FILE_NAME: usize = 255;
pub const SCHEMA_NAME: usize = 80;
pub const SCHEMA_VERSION: u64 = 99_999;
pub const SCHEMA_BYTES: usize = 32 * 1024;
pub const SCHEMA_DESCRIPTION: usize = 1_000;
pub const SCHEMAS: usize = 500;
pub const PAGE: usize = 1_000;
pub const TASKS: &str = "tasks";
pub const RESERVED: &str = "board.";
pub const TASK_LABEL: &str = "board.task";
pub const SCHEMAS_CHANNEL: &str = "schemas";
pub const FILES_CHANNEL: &str = "files";
const SHADOWS: [&str; 3] = ["constructor", "__proto__", "prototype"];
const BUILT_INS: [&str; 2] = ["git-commit", "deployment"];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attached {
    pub file: String,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Say {
    Post {
        channel: String,
        re: Option<MessageId>,
        reply_to: Option<MessageId>,
        text: String,
        labels: BTreeMap<String, String>,
        files: Vec<Attached>,
    },
    Edit {
        message: MessageId,
        text: String,
    },
    Delete {
        message: MessageId,
    },
    React {
        message: MessageId,
        emoji: String,
        on: bool,
    },
    Label {
        message: MessageId,
        key: String,
        value: Option<String>,
    },
    Schema {
        name: String,
        version: u64,
        description: String,
        definition: Value,
    },
    File {
        hash: String,
        size: u64,
        media: String,
    },
}

impl Say {
    const fn message_id(&self) -> Option<&MessageId> {
        match self {
            Self::Edit { message, .. }
            | Self::Delete { message }
            | Self::React { message, .. }
            | Self::Label { message, .. } => Some(message),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Block {
    pub schema: String,
    pub version: u64,
    pub data: Value,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub id: MessageId,
    pub seq: u64,
    pub version: u64,
    pub by: String,
    pub at_ms: u64,
    pub channel: String,
    pub re: Option<MessageId>,
    pub reply_to: Option<MessageId>,
    pub text: String,
    pub labels: BTreeMap<String, String>,
    pub reactions: BTreeMap<String, BTreeSet<String>>,
    pub files: Vec<Attached>,
    pub blocks: Vec<Block>,
    pub task: bool,
    pub deleted: bool,
    pub edits: u64,
}

impl Message {
    pub fn root(&self) -> &MessageId {
        self.re.as_ref().unwrap_or(&self.id)
    }

    fn new(
        seq: u64,
        event: &Event,
        id: MessageId,
        channel: String,
        re: Option<MessageId>,
        text: &str,
        labels: BTreeMap<String, String>,
        blocks: Vec<Block>,
    ) -> Self {
        Self {
            id,
            seq,
            version: seq,
            by: event.by.clone(),
            at_ms: event.at_ms,
            channel,
            reply_to: re.clone(),
            re,
            text: text.to_owned(),
            labels,
            reactions: BTreeMap::new(),
            files: Vec::new(),
            blocks,
            task: false,
            deleted: false,
            edits: 0,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Schema {
    pub name: String,
    pub version: u64,
    pub description: String,
    pub definition: Value,
    pub by: Option<String>,
    pub seq: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct File {
    pub hash: String,
    pub size: u64,
    pub media: String,
    pub by: String,
    pub seq: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Channel {
    pub last: u64,
    pub messages: u64,
    pub threads: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Refusal {
    UnknownMessage(MessageId),
    NotAuthor,
    Deleted(MessageId),
    NotRoot(MessageId),
    OtherThread(MessageId),
    OtherChannel(String),
    Channel(String),
    Text { chars: u64, max: u64 },
    Empty,
    Label(String),
    Reserved(String),
    Emoji(String),
    Files(usize),
    UnknownFile(String),
    FileSize(u64),
    FileName(String),
    FileConflict(String),
    Schema(String),
    SchemaImmutable(String),
    ReservedSchema(String),
    TooManySchemas,
    UnknownSchema(String),
    Block(String),
    TaskRoot(TaskId),
}

impl From<Refusal> for Rejection {
    fn from(refusal: Refusal) -> Self {
        Self::Said(refusal)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Said {
    messages: BTreeMap<MessageId, Box<Message>>,
    order: BTreeSet<(u64, MessageId)>,
    replies: BTreeMap<MessageId, Vec<MessageId>>,
    channels: BTreeMap<String, Channel>,
    #[serde(with = "crate::pairs")]
    schemas: BTreeMap<(String, u64), Schema>,
    files: BTreeMap<String, File>,
    #[serde(default)]
    text_limit: Option<u64>,
}

impl Said {
    fn drop_tree(&mut self, mut doomed: Vec<MessageId>) {
        while let Some(id) = doomed.pop() {
            doomed.extend(self.replies.remove(&id).unwrap_or_default());
            if let Some(m) = self.messages.remove(&id) {
                self.order.remove(&(m.seq, id));
            }
        }
    }

    pub(crate) fn forget(&mut self, task: &str) {
        let root = MessageId(task.to_owned());
        if self.messages.get(&root).is_some_and(|m| m.task) {
            self.drop_tree(vec![root]);
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.messages.len()
    }

    #[cfg(test)]
    pub(crate) fn replies_to(&self, task: &str) -> usize {
        self.replies
            .get(&MessageId(task.to_owned()))
            .map_or(0, Vec::len)
    }

    pub(crate) fn trim(&mut self, task: &str, keep: usize) {
        let root = MessageId(task.to_owned());
        if !self.messages.get(&root).is_some_and(|m| m.task) {
            return;
        }
        let Some(list) = self.replies.get_mut(&root) else {
            return;
        };
        let over = list.len().saturating_sub(keep);
        let doomed = list.drain(..over).collect();
        self.drop_tree(doomed);
    }

    pub const fn new() -> Self {
        Self {
            messages: BTreeMap::new(),
            order: BTreeSet::new(),
            replies: BTreeMap::new(),
            channels: BTreeMap::new(),
            schemas: BTreeMap::new(),
            files: BTreeMap::new(),
            text_limit: None,
        }
    }

    fn post(&mut self, m: Message) {
        assert!(
            !self.messages.contains_key(&m.id),
            "a message is posted once"
        );
        assert!(
            m.re.is_none() || m.reply_to.is_some(),
            "a reply names its target"
        );
        let channel = self.channels.entry(m.channel.clone()).or_default();
        assert!(channel.last <= m.seq, "a channel grows in log order");
        channel.last = m.seq;
        channel.messages += 1;
        match &m.re {
            Some(root) => self
                .replies
                .entry(root.clone())
                .or_default()
                .push(m.id.clone()),
            None => channel.threads += 1,
        }
        self.order.insert((m.seq, m.id.clone()));
        self.messages.insert(m.id.clone(), Box::new(m));
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Query {
    pub channel: Option<String>,
    pub re: Option<MessageId>,
    pub by: Option<String>,
    pub labels: Vec<(String, Option<String>)>,
    pub after: u64,
    pub limit: usize,
    pub at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct View<'a> {
    pub message: &'a Message,
    pub labels: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page<'a> {
    pub messages: Vec<View<'a>>,
    pub cursor: u64,
}

fn segment(segment: &str, more: &[u8]) -> bool {
    let mut bytes = segment.bytes();
    bytes
        .next()
        .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || more.contains(&b))
}

pub fn channel_ok(path: &str) -> bool {
    path.len() <= CHANNEL && path.split('/').all(|p| segment(p, b"_-"))
}

pub fn key_ok(key: &str) -> bool {
    key.len() <= LABEL_KEY && segment(key, b"_.-") && !SHADOWS.contains(&key)
}

pub fn value_ok(value: &str) -> bool {
    value.chars().count() <= LABEL_VALUE && !value.chars().any(char::is_control)
}

pub fn emoji_ok(emoji: &str) -> bool {
    emoji.len() <= EMOJI && segment(emoji, b"_+-") && !SHADOWS.contains(&emoji)
}

pub fn hash_ok(hash: &str) -> bool {
    hash.len() == 64
        && hash
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn plain(text: &str, most: usize) -> bool {
    !text.is_empty() && text.len() <= most && !text.chars().any(char::is_control)
}

pub fn schema_name_ok(name: &str) -> bool {
    name.len() <= SCHEMA_NAME
        && name.bytes().next().is_some_and(|b| b.is_ascii_lowercase())
        && segment(name, b"._-")
}

pub fn built_in(name: &str, version: u64) -> Option<Value> {
    match (name, version) {
        ("git-commit", 1) => Some(json!({
            "type": "object",
            "required": ["sha", "title"],
            "properties": { "sha": { "type": "string" }, "title": { "type": "string" } },
        })),
        ("deployment", 1) => Some(json!({
            "type": "object",
            "required": ["url"],
            "properties": { "url": { "type": "string", "format": "uri" }, "sha": { "type": "string" } },
        })),
        _ => None,
    }
}

fn label_ok(key: &str, value: Option<&str>) -> Result<(), Refusal> {
    if key.starts_with(RESERVED) && !mutated(Mutation::ReservedLabelsWritable) {
        return Err(Refusal::Reserved(key.to_owned()));
    }
    if mutated(Mutation::NamesUnchecked) || (key_ok(key) && value.is_none_or(value_ok)) {
        Ok(())
    } else {
        Err(Refusal::Label(key.to_owned()))
    }
}

fn labels_ok(labels: &BTreeMap<String, String>) -> Result<(), Refusal> {
    labels.iter().try_for_each(|(k, v)| label_ok(k, Some(v)))
}

impl Fold {
    pub const fn said(&self) -> &Said {
        &self.said
    }
    pub const fn text_limit(&self) -> Option<u64> {
        self.said.text_limit
    }

    pub(crate) fn limit_text(&mut self, chars: Option<u64>) {
        if mutated(Mutation::TextLimitStuck) && self.said.text_limit.is_some() {
            return;
        }
        self.said.text_limit = chars;
        assert_eq!(self.said.text_limit, chars);
    }

    pub(crate) fn over_limit(&self, text: &str) -> Option<(u64, u64)> {
        if mutated(Mutation::TextLimitIgnored) {
            return None;
        }
        let max = self.said.text_limit?;
        let chars = text.chars().count() as u64;
        let over = if mutated(Mutation::TextLimitOffByOne) {
            chars >= max
        } else {
            chars > max
        };
        over.then_some((chars, max))
    }

    fn text_ok(&self, text: &str, may_be_empty: bool) -> Result<(), Refusal> {
        if mutated(Mutation::TextLimitIgnored) {
            return Ok(());
        }
        if let Some((chars, max)) = self.over_limit(text) {
            assert!(chars > max || mutated(Mutation::TextLimitOffByOne));
            return Err(Refusal::Text { chars, max });
        }
        if text.is_empty() && !may_be_empty {
            return Err(Refusal::Empty);
        }
        Ok(())
    }

    pub(crate) fn judge(&self, event: &Event) -> Result<(), Rejection> {
        self.admit(&event.by, event.at_ms, &event.op)?;
        self.said_ok(event)
    }

    fn said_ok(&self, event: &Event) -> Result<(), Rejection> {
        match &event.op {
            Op::Post { task } => self.root_ok(task),
            Op::Tasks(TaskOp::Batch { name, tasks }) => resolve(name, tasks)
                .iter()
                .try_for_each(|t| self.root_ok(t)),
            Op::Reply { body, .. } => {
                if self
                    .said
                    .messages
                    .contains_key(&MessageId(event.id.0.clone()))
                {
                    return Err(Rejection::Exists);
                }
                Ok(self.text_ok(body, true)?)
            }
            Op::Say { say } => self.say_ok(event, say),
            _ => Ok(()),
        }
    }

    fn root_ok(&self, task: &NewTask) -> Result<(), Rejection> {
        labels_ok(&task.labels)?;
        match self.said.messages.get(&MessageId(task.id.0.clone())) {
            Some(root) if root.re.is_some() => Err(Refusal::NotRoot(root.id.clone()).into()),
            Some(root) if root.deleted => Err(Refusal::Deleted(root.id.clone()).into()),
            Some(_) => Ok(()),
            None => Ok(self.text_ok(&task.spec, true)?),
        }
    }

    fn live(&self, id: &MessageId) -> Result<&Message, Refusal> {
        let m = self
            .said
            .messages
            .get(id)
            .ok_or_else(|| Refusal::UnknownMessage(id.clone()))?;
        if m.deleted && !mutated(Mutation::TombstonesEditable) {
            return Err(Refusal::Deleted(id.clone()));
        }
        Ok(m)
    }

    fn mine(&self, event: &Event, id: &MessageId) -> Result<&Message, Refusal> {
        let m = self.live(id)?;
        if m.by != event.by && !mutated(Mutation::EditsByAnyone) {
            return Err(Refusal::NotAuthor);
        }
        Ok(m)
    }

    pub fn definition(&self, name: &str, version: u64) -> Option<Value> {
        built_in(name, version).or_else(|| {
            self.said
                .schemas
                .get(&(name.to_owned(), version))
                .map(|s| s.definition.clone())
        })
    }

    fn blocks(&self, text: &str) -> Result<Vec<Block>, Refusal> {
        blocks::read(text, |name, version| self.definition(name, version))
    }

    fn checked(&self, text: &str) -> Result<(), Refusal> {
        if mutated(Mutation::BlocksUnchecked) {
            Ok(())
        } else {
            self.blocks(text).map(drop)
        }
    }

    fn files_ok(&self, files: &[Attached]) -> Result<(), Refusal> {
        if files.len() > FILES && !mutated(Mutation::FileLimitIgnored) {
            return Err(Refusal::Files(files.len()));
        }
        for a in files {
            if !self.said.files.contains_key(&a.file) && !mutated(Mutation::UnknownFilesAccepted) {
                return Err(Refusal::UnknownFile(a.file.clone()));
            }
            if !mutated(Mutation::NamesUnchecked)
                && (!plain(&a.name, FILE_NAME) || a.name.contains('/'))
            {
                return Err(Refusal::FileName(a.name.clone()));
            }
        }
        Ok(())
    }

    fn thread_ok(
        &self,
        channel: &str,
        re: Option<&MessageId>,
        reply_to: Option<&MessageId>,
    ) -> Result<(), Refusal> {
        let nests = mutated(Mutation::RepliesNest);
        let Some(root) = re else {
            return match reply_to {
                Some(t) => Err(Refusal::OtherThread(t.clone())),
                None => Ok(()),
            };
        };
        let found = self.live(root)?;
        if found.re.is_some() && !nests {
            return Err(Refusal::NotRoot(root.clone()));
        }
        if found.channel != channel && !nests {
            return Err(Refusal::OtherChannel(found.channel.clone()));
        }
        let target = reply_to.ok_or_else(|| Refusal::OtherThread(root.clone()))?;
        let aim = self
            .said
            .messages
            .get(target)
            .ok_or_else(|| Refusal::UnknownMessage(target.clone()))?;
        if aim.root() != root && !nests {
            return Err(Refusal::OtherThread(target.clone()));
        }
        Ok(())
    }

    fn say_ok(&self, event: &Event, say: &Say) -> Result<(), Rejection> {
        let names = !mutated(Mutation::NamesUnchecked);
        match say {
            Say::Post {
                channel,
                re,
                reply_to,
                text,
                labels,
                files,
            } => {
                if self
                    .said
                    .messages
                    .contains_key(&MessageId(event.id.0.clone()))
                    || self.tasks.contains_key(&TaskId(event.id.0.clone()))
                {
                    return Err(Rejection::Exists);
                }
                if names && !channel_ok(channel) {
                    return Err(Refusal::Channel(channel.clone()).into());
                }
                self.text_ok(text, !files.is_empty())?;
                labels_ok(labels)?;
                self.files_ok(files)?;
                self.thread_ok(channel, re.as_ref(), reply_to.as_ref())?;
                Ok(self.checked(text)?)
            }
            Say::Edit { message, text } => {
                let found = self.mine(event, message)?;
                if found.task && !mutated(Mutation::TaskRootsEditable) {
                    return Err(Refusal::TaskRoot(TaskId(message.0.clone())).into());
                }
                self.text_ok(text, !found.files.is_empty())?;
                Ok(self.checked(text)?)
            }
            Say::Delete { message } => self.mine(event, message).map(drop).map_err(Rejection::Said),
            Say::React { message, emoji, .. } => {
                self.live(message)?;
                if names && !emoji_ok(emoji) {
                    return Err(Refusal::Emoji(emoji.clone()).into());
                }
                Ok(())
            }
            Say::Label {
                message,
                key,
                value,
            } => {
                self.live(message)?;
                Ok(label_ok(key, value.as_deref())?)
            }
            Say::Schema {
                name,
                version,
                description,
                definition,
            } => Ok(self.schema_ok(name, *version, description, definition)?),
            Say::File { hash, size, media } => {
                if names && (!hash_ok(hash) || !plain(media, FILE_NAME)) {
                    return Err(Refusal::FileName(hash.clone()).into());
                }
                if *size > FILE_BYTES && !mutated(Mutation::FileLimitIgnored) {
                    return Err(Refusal::FileSize(*size).into());
                }
                match self.said.files.get(hash) {
                    Some(f) if f.size != *size => Err(Refusal::FileConflict(hash.clone()).into()),
                    _ => Ok(()),
                }
            }
        }
    }

    fn schema_ok(
        &self,
        name: &str,
        version: u64,
        description: &str,
        definition: &Value,
    ) -> Result<(), Refusal> {
        let shape = !mutated(Mutation::SchemaShapeIgnored);
        let mutable = mutated(Mutation::SchemasMutable);
        let id = format!("{name}@{version}");
        if shape && (!schema_name_ok(name) || !(1..=SCHEMA_VERSION).contains(&version)) {
            return Err(Refusal::Schema(format!(
                "{id} is not a schema name and version"
            )));
        }
        if BUILT_INS.contains(&name) && !mutable {
            return Err(Refusal::ReservedSchema(name.to_owned()));
        }
        match self.said.schemas.get(&(name.to_owned(), version)) {
            Some(old) if old.definition == *definition && old.description == description => {
                return Ok(());
            }
            Some(_) if !mutable => return Err(Refusal::SchemaImmutable(id)),
            _ => {}
        }
        if !shape {
            return Ok(());
        }
        if self.said.schemas.len() >= SCHEMAS {
            return Err(Refusal::TooManySchemas);
        }
        if description.chars().count() > SCHEMA_DESCRIPTION
            || description.chars().any(char::is_control)
        {
            return Err(Refusal::Schema(format!(
                "{id} has a description that is too long"
            )));
        }
        let bytes = serde_json::to_string(definition).map_or(usize::MAX, |j| j.len());
        if bytes > SCHEMA_BYTES {
            return Err(Refusal::Schema(format!("{id} is {bytes} bytes of JSON")));
        }
        blocks::definition(definition).map_err(|e| Refusal::Schema(format!("{id}: {e}")))
    }

    pub(crate) fn hear(&mut self, seq: u64, event: &Event) {
        match &event.op {
            Op::Post { task } => self.root(task, seq, event),
            Op::Tasks(TaskOp::Batch { name, tasks }) => {
                for task in resolve(name, tasks) {
                    self.root(&task, seq, event);
                }
            }
            Op::Reply { task, body } => {
                let root = MessageId(task.0.clone());
                let Some(channel) = self.said.messages.get(&root).map(|r| r.channel.clone()) else {
                    return;
                };
                self.said.post(Message::new(
                    seq,
                    event,
                    MessageId(event.id.0.clone()),
                    channel,
                    Some(root),
                    body,
                    BTreeMap::new(),
                    Vec::new(),
                ));
            }
            Op::Say { say } => self.said_apply(seq, event, say),
            _ => {}
        }
    }

    fn root(&mut self, task: &NewTask, seq: u64, event: &Event) {
        let id = MessageId(task.id.0.clone());
        if let Some(root) = self.said.messages.get_mut(&id) {
            root.task = true;
            root.version = seq;
            return;
        }
        let channel = task
            .parent
            .as_ref()
            .and_then(|p| self.said.messages.get(&MessageId(p.0.clone())))
            .map_or_else(|| TASKS.to_owned(), |p| p.channel.clone());
        let mut root = Message::new(
            seq,
            event,
            id,
            channel,
            None,
            &task.spec,
            task.labels.clone(),
            Vec::new(),
        );
        root.task = true;
        self.said.post(root);
    }

    fn said_apply(&mut self, seq: u64, event: &Event, say: &Say) {
        let blocks = match say {
            Say::Post { text, .. } | Say::Edit { text, .. } => {
                self.blocks(text).unwrap_or_default()
            }
            _ => Vec::new(),
        };
        match say {
            Say::Post {
                channel,
                re,
                reply_to,
                text,
                labels,
                files,
            } => {
                let mut posted = Message::new(
                    seq,
                    event,
                    MessageId(event.id.0.clone()),
                    channel.clone(),
                    re.clone(),
                    text,
                    labels.clone(),
                    blocks,
                );
                if re.is_some() {
                    posted.reply_to.clone_from(reply_to);
                }
                posted.files.clone_from(files);
                self.said.post(posted);
            }
            Say::Schema {
                name,
                version,
                description,
                definition,
            } => {
                let key = (name.clone(), *version);
                if self.said.schemas.contains_key(&key) && !mutated(Mutation::SchemasMutable) {
                    return;
                }
                self.said.schemas.insert(
                    key,
                    Schema {
                        name: name.clone(),
                        version: *version,
                        description: description.clone(),
                        definition: definition.clone(),
                        by: Some(event.by.clone()),
                        seq,
                    },
                );
            }
            Say::File { hash, size, media } => {
                self.said.files.entry(hash.clone()).or_insert_with(|| File {
                    hash: hash.clone(),
                    size: *size,
                    media: media.clone(),
                    by: event.by.clone(),
                    seq,
                });
            }
            _ => {
                let Some(found) = say
                    .message_id()
                    .and_then(|id| self.said.messages.get_mut(id))
                else {
                    return;
                };
                found.version = seq;
                match say {
                    Say::Edit { text, .. } => {
                        found.text.clone_from(text);
                        found.blocks = blocks;
                        found.edits += 1;
                    }
                    Say::Delete { message } => {
                        found.deleted = true;
                        found.text.clear();
                        found.labels.clear();
                        found.reactions.clear();
                        found.files.clear();
                        found.blocks.clear();
                        if found.task && !mutated(Mutation::DeleteKeepsTask) {
                            self.cancel(
                                seq,
                                event,
                                &TaskId(message.0.clone()),
                                "deleted".to_owned(),
                            );
                        }
                    }
                    Say::React {
                        emoji, on: true, ..
                    } => {
                        found
                            .reactions
                            .entry(emoji.clone())
                            .or_default()
                            .insert(event.by.clone());
                    }
                    Say::React {
                        emoji, on: false, ..
                    } if mutated(Mutation::ReactionsShared) => {
                        found.reactions.remove(emoji);
                    }
                    Say::React {
                        emoji, on: false, ..
                    } => {
                        prune_set(&mut found.reactions, emoji, &event.by);
                    }
                    Say::Label {
                        key,
                        value: Some(v),
                        ..
                    } => {
                        found.labels.insert(key.clone(), v.clone());
                    }
                    Say::Label {
                        key, value: None, ..
                    } => {
                        found.labels.remove(key);
                    }
                    _ => {}
                }
            }
        }
    }

    pub fn channel_of<'a>(&'a self, say: &'a Say) -> Option<&'a str> {
        match say {
            Say::Post { channel, .. } => Some(channel),
            _ => self
                .said
                .messages
                .get(say.message_id()?)
                .map(|f| f.channel.as_str()),
        }
    }

    pub fn message(&self, id: &MessageId) -> Option<&Message> {
        self.said.messages.get(id).map(|m| &**m)
    }

    pub fn messages(&self) -> impl Iterator<Item = &Message> + '_ {
        self.said
            .order
            .iter()
            .map(|(_, id)| &*self.said.messages[id])
    }

    pub fn thread(&self, root: &MessageId) -> Vec<&Message> {
        let Some(found) = self.said.messages.get(root).filter(|f| f.re.is_none()) else {
            return Vec::new();
        };
        let replies = self.said.replies.get(root).into_iter().flatten();
        std::iter::once(&**found)
            .chain(replies.map(|id| &*self.said.messages[id]))
            .collect()
    }

    pub const fn channels(&self) -> &BTreeMap<String, Channel> {
        &self.said.channels
    }

    pub fn schema(&self, name: &str, version: u64) -> Option<&Schema> {
        self.said.schemas.get(&(name.to_owned(), version))
    }

    pub fn schemas(&self) -> impl Iterator<Item = &Schema> + '_ {
        self.said.schemas.values()
    }

    pub fn file(&self, hash: &str) -> Option<&File> {
        self.said.files.get(hash)
    }

    pub fn task_state(&self, id: &TaskId, at_ms: u64) -> Option<&'static str> {
        let task = self.tasks.get(id)?;
        Some(match &task.phase {
            Phase::Claimed { .. } if mutated(Mutation::TaskLabelStale) => "claimed",
            Phase::Open | Phase::Claimed { .. } => match self.claimable(id, at_ms) {
                Ok(_) => "ready",
                Err(Rejection::Waiting(_)) => "waiting",
                Err(_) => "claimed",
            },
            Phase::Done { .. } => "completed",
            Phase::Failed { .. } => "failed",
            Phase::Cancelled { .. } => "canceled",
            Phase::Blocked { .. } => "blocked",
        })
    }

    pub fn labels(&self, message: &Message, at_ms: u64) -> BTreeMap<String, String> {
        if message.deleted {
            return BTreeMap::new();
        }
        let mut labels = message.labels.clone();
        if message.task
            && let Some(state) = self.task_state(&TaskId(message.id.0.clone()), at_ms)
        {
            labels.insert(TASK_LABEL.to_owned(), state.to_owned());
        }
        labels
    }

    pub fn read(&self, query: &Query) -> Page<'_> {
        self.read_as(None, query)
    }

    pub fn read_as(&self, actor: Option<&Actor>, query: &Query) -> Page<'_> {
        assert!(
            query.limit > 0 && query.limit <= PAGE,
            "a page holds 1 to {PAGE} messages"
        );
        let from = if mutated(Mutation::CursorInclusive) {
            query.after
        } else {
            query.after.saturating_add(1)
        };
        let mut messages = Vec::new();
        let mut cursor = self.next - 1;
        for (_, id) in self.said.order.range((from, MessageId(String::new()))..) {
            let m = &self.said.messages[id];
            let place = query
                .channel
                .as_ref()
                .is_none_or(|ch| match ch.strip_suffix('/') {
                    Some(p) => m
                        .channel
                        .strip_prefix(p)
                        .is_some_and(|r| r.starts_with('/')),
                    None => m.channel == *ch,
                });
            if !place
                || actor.is_some_and(|a| !self.hears(a, m))
                || query.re.as_ref().is_some_and(|r| m.root() != r)
                || query.by.as_ref().is_some_and(|by| m.by != *by)
            {
                continue;
            }
            let labels = self.labels(m, query.at_ms);
            if !query.labels.iter().all(|(k, v)| match v {
                Some(v) => labels.get(k) == Some(v),
                None => labels.contains_key(k),
            }) {
                continue;
            }
            if messages.len() == query.limit {
                if let Some(at) = messages
                    .iter()
                    .position(|v: &View<'_>| v.message.seq == m.seq)
                    .filter(|&a| a > 0)
                {
                    messages.truncate(at);
                }
                cursor = messages.last().map_or(cursor, |v: &View<'_>| v.message.seq);
                break;
            }
            messages.push(View { message: m, labels });
        }
        Page { messages, cursor }
    }

    pub fn changes(&self, after: u64, limit: usize) -> Vec<&Message> {
        assert!(
            limit > 0 && limit <= PAGE,
            "a page holds 1 to {PAGE} messages"
        );
        let mut changed: Vec<_> = self
            .said
            .messages
            .values()
            .map(|m| &**m)
            .filter(|m| m.version > after)
            .collect();
        changed.sort_by_key(|m| m.version);
        changed.truncate(limit);
        changed
    }

    fn home<'a>(&'a self, message: &'a Message) -> &'a str {
        match self.said.messages.get(message.root()) {
            Some(root) if root.task => &root.id.0,
            _ => &message.channel,
        }
    }

    pub fn hears(&self, actor: &Actor, message: &Message) -> bool {
        mutated(Mutation::MessagesLeak) || self.access.reads(actor, self.home(message))
    }

    pub(crate) fn say_allowed(&self, actor: &Actor, say: &Say) -> Result<(), Rejection> {
        if mutated(Mutation::SaysUnchecked) {
            return Ok(());
        }
        let (place, can) = match say {
            Say::Post { channel, re, .. } => {
                let place = re
                    .as_ref()
                    .and_then(|r| self.said.messages.get(r))
                    .map_or(channel.as_str(), |r| self.home(r));
                (place.to_owned(), Can::Post)
            }
            Say::Schema { name, .. } => (format!("{SCHEMAS_CHANNEL}/{name}"), Can::Post),
            Say::File { .. } => (FILES_CHANNEL.to_owned(), Can::Post),
            _ => {
                let msg = say.message_id().expect("message op");
                let found = self
                    .said
                    .messages
                    .get(msg)
                    .filter(|f| self.access.reads(actor, self.home(f)))
                    .ok_or_else(|| Refusal::UnknownMessage(msg.clone()))?;
                let can = match say {
                    Say::React { .. } => Can::React,
                    Say::Label { .. } => Can::Label,
                    _ => Can::Post,
                };
                (self.home(found).to_owned(), can)
            }
        };
        self.access.need(actor, &place, Can::Read)?;
        self.access.need(actor, &place, can)
    }

    pub fn heard_by<'a>(&'a self, actor: &'a Actor) -> impl Iterator<Item = &'a Message> + 'a {
        self.messages().filter(move |m| self.hears(actor, m))
    }
}
