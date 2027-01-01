use std::borrow::Borrow;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::ops::{BitOr, BitOrAssign, Deref};

mod case_fold;
mod entities;
mod first_pass;
mod parse;
mod scan;

pub use parse::{OffsetIter, Parser};

const INLINE_BYTES_MAX: usize = 3 * std::mem::size_of::<isize>() - 2;

#[derive(Clone, Copy, Debug, Eq)]
pub struct InlineStr {
    bytes: [u8; INLINE_BYTES_MAX],
    length: u8,
}

impl From<char> for InlineStr {
    fn from(character: char) -> Self {
        let mut bytes = [0; INLINE_BYTES_MAX];
        let length = character.encode_utf8(&mut bytes).len() as u8;
        Self { bytes, length }
    }
}

impl Deref for InlineStr {
    type Target = str;

    fn deref(&self) -> &str {
        std::str::from_utf8(&self.bytes[..usize::from(self.length)])
            .expect("inline string holds valid utf-8")
    }
}

impl PartialEq for InlineStr {
    fn eq(&self, other: &Self) -> bool {
        **self == **other
    }
}

#[derive(Clone, Debug, Eq)]
pub enum CowStr<'a> {
    Boxed(Box<str>),
    Borrowed(&'a str),
    Inlined(InlineStr),
}

impl CowStr<'_> {
    pub fn into_string(self) -> String {
        match self {
            Self::Boxed(text) => text.into(),
            Self::Borrowed(text) => text.to_owned(),
            Self::Inlined(text) => text.deref().to_owned(),
        }
    }

    pub fn into_static(self) -> CowStr<'static> {
        match self {
            Self::Boxed(text) => CowStr::Boxed(text),
            Self::Borrowed(text) => CowStr::Boxed(text.into()),
            Self::Inlined(text) => CowStr::Inlined(text),
        }
    }
}

impl Deref for CowStr<'_> {
    type Target = str;

    fn deref(&self) -> &str {
        match self {
            Self::Boxed(text) => text,
            Self::Borrowed(text) => text,
            Self::Inlined(text) => text,
        }
    }
}

impl AsRef<str> for CowStr<'_> {
    fn as_ref(&self) -> &str {
        self
    }
}

impl Borrow<str> for CowStr<'_> {
    fn borrow(&self) -> &str {
        self
    }
}

impl PartialEq for CowStr<'_> {
    fn eq(&self, other: &Self) -> bool {
        **self == **other
    }
}

impl Hash for CowStr<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.deref().hash(state);
    }
}

impl<'a> From<&'a str> for CowStr<'a> {
    fn from(text: &'a str) -> Self {
        Self::Borrowed(text)
    }
}

impl From<String> for CowStr<'_> {
    fn from(text: String) -> Self {
        Self::Boxed(text.into_boxed_str())
    }
}

impl From<char> for CowStr<'_> {
    fn from(character: char) -> Self {
        Self::Inlined(character.into())
    }
}

impl From<CowStr<'_>> for String {
    fn from(text: CowStr<'_>) -> Self {
        text.into_string()
    }
}

impl fmt::Display for CowStr<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Options(u32);

impl Options {
    pub const ENABLE_TABLES: Self = Self(1 << 1);
    pub const ENABLE_FOOTNOTES: Self = Self(1 << 2);
    pub const ENABLE_STRIKETHROUGH: Self = Self(1 << 3);
    pub const ENABLE_TASKLISTS: Self = Self(1 << 4);
    pub const ENABLE_SMART_PUNCTUATION: Self = Self(1 << 5);
    pub const ENABLE_GFM: Self = Self(1 << 11);

    pub const fn empty() -> Self {
        Self(0)
    }

    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

impl BitOr for Options {
    type Output = Self;

    fn bitor(self, other: Self) -> Self {
        self.union(other)
    }
}

impl BitOrAssign for Options {
    fn bitor_assign(&mut self, other: Self) {
        *self = self.union(other);
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum CodeBlockKind<'a> {
    Indented,
    Fenced(CowStr<'a>),
}

impl CodeBlockKind<'_> {
    pub const fn is_indented(&self) -> bool {
        matches!(*self, Self::Indented)
    }

    pub const fn is_fenced(&self) -> bool {
        matches!(*self, Self::Fenced(_))
    }

    pub fn into_static(self) -> CodeBlockKind<'static> {
        match self {
            Self::Indented => CodeBlockKind::Indented,
            Self::Fenced(language) => CodeBlockKind::Fenced(language.into_static()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BlockQuoteKind {
    Note,
    Tip,
    Important,
    Warning,
    Caution,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Tag<'a> {
    Paragraph,
    Heading {
        level: HeadingLevel,
    },
    BlockQuote(Option<BlockQuoteKind>),
    CodeBlock(CodeBlockKind<'a>),
    HtmlBlock,
    List(Option<u64>),
    Item,
    FootnoteDefinition(CowStr<'a>),
    Table(Vec<Alignment>),
    TableHead,
    TableRow,
    TableCell,
    Emphasis,
    Strong,
    Strikethrough,
    Link {
        link_type: LinkType,
        dest_url: CowStr<'a>,
        title: CowStr<'a>,
        id: CowStr<'a>,
    },
    Image {
        link_type: LinkType,
        dest_url: CowStr<'a>,
        title: CowStr<'a>,
        id: CowStr<'a>,
    },
}

impl Tag<'_> {
    pub const fn to_end(&self) -> TagEnd {
        match self {
            Self::Paragraph => TagEnd::Paragraph,
            Self::Heading { level } => TagEnd::Heading(*level),
            Self::BlockQuote(kind) => TagEnd::BlockQuote(*kind),
            Self::CodeBlock(_) => TagEnd::CodeBlock,
            Self::HtmlBlock => TagEnd::HtmlBlock,
            Self::List(start) => TagEnd::List(start.is_some()),
            Self::Item => TagEnd::Item,
            Self::FootnoteDefinition(_) => TagEnd::FootnoteDefinition,
            Self::Table(_) => TagEnd::Table,
            Self::TableHead => TagEnd::TableHead,
            Self::TableRow => TagEnd::TableRow,
            Self::TableCell => TagEnd::TableCell,
            Self::Emphasis => TagEnd::Emphasis,
            Self::Strong => TagEnd::Strong,
            Self::Strikethrough => TagEnd::Strikethrough,
            Self::Link { .. } => TagEnd::Link,
            Self::Image { .. } => TagEnd::Image,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TagEnd {
    Paragraph,
    Heading(HeadingLevel),
    BlockQuote(Option<BlockQuoteKind>),
    CodeBlock,
    HtmlBlock,
    List(bool),
    Item,
    FootnoteDefinition,
    Table,
    TableHead,
    TableRow,
    TableCell,
    Emphasis,
    Strong,
    Strikethrough,
    Link,
    Image,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum HeadingLevel {
    H1 = 1,
    H2,
    H3,
    H4,
    H5,
    H6,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkType {
    Inline,
    Reference,
    ReferenceUnknown,
    Collapsed,
    CollapsedUnknown,
    Shortcut,
    ShortcutUnknown,
    Autolink,
    Email,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Event<'a> {
    Start(Tag<'a>),
    End(TagEnd),
    Text(CowStr<'a>),
    Code(CowStr<'a>),
    Html(CowStr<'a>),
    InlineHtml(CowStr<'a>),
    FootnoteReference(CowStr<'a>),
    SoftBreak,
    HardBreak,
    Rule,
    TaskListMarker(bool),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Alignment {
    None,
    Left,
    Center,
    Right,
}
