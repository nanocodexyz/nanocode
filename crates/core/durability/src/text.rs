use std::{
    borrow::Borrow,
    cmp::Ordering,
    fmt,
    hash::{Hash, Hasher},
    ops::{Deref, Range},
    sync::Arc,
};

#[derive(Clone)]
pub struct Text {
    whole: Arc<str>,
    range: Range<usize>,
}

impl Text {
    #[must_use]
    pub fn slice(whole: &Arc<str>, range: Range<usize>) -> Self {
        assert!(
            range.end <= whole.len()
                && whole.is_char_boundary(range.start)
                && whole.is_char_boundary(range.end)
        );
        Self {
            whole: Arc::clone(whole),
            range,
        }
    }
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.whole[self.range.clone()]
    }
    #[must_use]
    pub fn into_arc(self) -> Arc<str> {
        if self.range.start == 0 && self.range.end == self.whole.len() {
            return self.whole;
        }
        Arc::from(self.as_str())
    }
    #[must_use]
    pub fn whole(&self) -> Option<&Arc<str>> {
        (self.range.start == 0 && self.range.end == self.whole.len()).then_some(&self.whole)
    }
}

impl Default for Text {
    fn default() -> Self {
        Self::from(Arc::<str>::default())
    }
}
impl From<Arc<str>> for Text {
    fn from(whole: Arc<str>) -> Self {
        let range = 0..whole.len();
        Self { whole, range }
    }
}
impl From<&str> for Text {
    fn from(text: &str) -> Self {
        Self::from(Arc::<str>::from(text))
    }
}
impl From<String> for Text {
    fn from(text: String) -> Self {
        Self::from(Arc::<str>::from(text))
    }
}
impl From<Box<str>> for Text {
    fn from(text: Box<str>) -> Self {
        Self::from(Arc::<str>::from(text))
    }
}
impl From<Text> for Arc<str> {
    fn from(text: Text) -> Self {
        text.into_arc()
    }
}
impl Deref for Text {
    type Target = str;
    fn deref(&self) -> &str {
        self.as_str()
    }
}
impl AsRef<str> for Text {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}
impl Borrow<str> for Text {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}
impl fmt::Debug for Text {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}
impl fmt::Display for Text {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self.as_str(), f)
    }
}
impl PartialEq for Text {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}
impl Eq for Text {}
impl PartialEq<str> for Text {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}
impl PartialEq<&str> for Text {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}
impl Hash for Text {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_str().hash(state);
    }
}
impl PartialOrd for Text {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Text {
    fn cmp(&self, other: &Self) -> Ordering {
        self.as_str().cmp(other.as_str())
    }
}
impl serde::Serialize for Text {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.as_str())
    }
}
impl<'de> serde::Deserialize<'de> for Text {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Arc::<str>::deserialize(d).map(Self::from)
    }
}
