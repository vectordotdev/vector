#[cfg(test)]
use std::borrow::Borrow;
use std::{
    borrow::Cow,
    cmp::Ordering,
    collections::{BTreeMap, btree_map::Entry, hash_map::DefaultHasher},
    fmt::{self, Display},
    hash::{Hash, Hasher},
    mem,
    sync::atomic::{self, AtomicUsize},
};

use indexmap::IndexSet;
use serde::{Deserialize, Serialize, Serializer, ser::SerializeSeq};
use vector_common::byte_size_of::ByteSizeOf;
use vector_config::{Configurable, GenerateError, Metadata, ToValue};
use vector_config_common::schema::{SchemaGenerator, SchemaObject};

/// A single tag value, either a bare tag or a value.
#[derive(Clone, Configurable, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(untagged)]
pub enum TagValue {
    /// Bare tag value.
    Bare,

    /// Tag value containing a string.
    #[configurable(metadata(serde::string_only))]
    Value(String),
}

impl From<String> for TagValue {
    fn from(value: String) -> Self {
        Self::Value(value)
    }
}

impl From<Option<String>> for TagValue {
    fn from(value: Option<String>) -> Self {
        match value {
            None => Self::Bare,
            Some(value) => Self::Value(value),
        }
    }
}

impl From<&str> for TagValue {
    fn from(value: &str) -> Self {
        Self::Value(value.to_string())
    }
}

impl From<Cow<'_, str>> for TagValue {
    fn from(value: Cow<'_, str>) -> Self {
        Self::Value(value.to_string())
    }
}

impl ByteSizeOf for TagValue {
    fn allocated_bytes(&self) -> usize {
        match self {
            Self::Bare => 0,
            Self::Value(value) => value.allocated_bytes(),
        }
    }
}

impl TagValue {
    pub fn as_option(&self) -> Option<&str> {
        match self {
            Self::Bare => None,
            Self::Value(value) => Some(value.as_str()),
        }
    }

    pub fn into_option(self) -> Option<String> {
        match self {
            Self::Bare => None,
            Self::Value(value) => Some(value),
        }
    }

    pub fn is_bare(&self) -> bool {
        matches!(self, Self::Bare)
    }

    pub fn is_value(&self) -> bool {
        matches!(self, Self::Value(_))
    }

    #[must_use]
    pub fn take(&mut self) -> Self {
        mem::replace(self, Self::Bare)
    }
}

type TagValueRef<'a> = Option<&'a str>;

/// Tag values for a metric series: a string, null, or an array of strings and nulls.
#[derive(Clone, Configurable, Debug, Deserialize, Eq, PartialEq, Default)]
// Derive the schema from the serialized representation, but keep the streaming
// serializer below to avoid cloning the set through Serde's `into` conversion.
#[serde(untagged, from = "TagValueSetRepr", into = "TagValueSetRepr")]
pub enum TagValueSet {
    /// This represents a set containing no value.
    #[default]
    Empty,

    /// This represents a set containing a single value. This is stored separately to avoid the
    /// overhead of allocating a hash table for the common case of a single value for a tag.
    Single(TagValue),

    /// This holds an actual set of values. This variant will be automatically created when a single
    /// value is added to, and reduced down to a single value when the length is reduced to 1.  An
    /// index set is used for this set, as it preserves the insertion order of the contained
    /// elements. This allows us to retrieve the last element inserted which in turn allows us to
    /// emulate the set having a single value.
    Set(IndexSet<TagValue>),
}

impl Display for TagValueSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (i, value) in self.iter().enumerate() {
            if i != 0 {
                write!(f, ", ")?;
            }
            if let Some(value) = value {
                write!(f, "\"{value}\"")?;
            } else {
                write!(f, "null")?;
            }
        }
        Ok(())
    }
}

impl TagValueSet {
    /// Convert this set into a single value, mimicking the behavior of this set being just a plain
    /// single string while still storing all of the values.
    pub fn into_single(self) -> Option<String> {
        match self {
            Self::Empty => None,
            Self::Single(tag) => tag.into_option(),
            Self::Set(set) => set
                .into_iter()
                .rfind(TagValue::is_value)
                .and_then(TagValue::into_option),
        }
    }

    /// Get the "single" value of this set, mimicking the behavior of this set being just a plain
    /// single string while still storing all of the values.
    pub fn as_single(&self) -> Option<&str> {
        match self {
            Self::Empty => None,
            Self::Single(tag) => tag.as_option(),
            Self::Set(set) => set
                .iter()
                .rfind(|tag| tag.is_value())
                .and_then(TagValue::as_option),
        }
    }

    /// Reduce this tag set to either a simple single tag or an empty set.
    fn reduce_to_simple(&mut self) {
        match self {
            Self::Empty => (),
            Self::Single(tag) => {
                if tag == &TagValue::Bare {
                    *self = Self::Empty;
                }
            }
            Self::Set(set) => {
                // Extract the last element of the set that has a value and convert it back into
                // self as a single value.
                *self = std::mem::take(set)
                    .into_iter()
                    .rfind(TagValue::is_value)
                    .map_or(Self::Empty, Self::Single);
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        match self {
            Self::Empty => true,
            Self::Single(_) | Self::Set(_) => false, // the `Set` variant will never be empty
        }
    }

    pub fn len(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::Single(_) => 1,
            Self::Set(set) => set.len(),
        }
    }

    #[cfg(test)]
    fn contains<T>(&self, value: &T) -> bool
    where
        T: Eq + Hash + PartialEq<TagValue>,
        TagValue: Borrow<T>,
    {
        match self {
            Self::Empty => false,
            Self::Single(tag) => value == tag,
            Self::Set(set) => set.contains(value),
        }
    }

    fn insert(&mut self, value: impl Into<TagValue>) -> bool {
        let value = value.into();
        match self {
            Self::Empty => {
                *self = Self::Single(value);
                false
            }
            Self::Single(single) => {
                // Need to take ownership of the single value to optionally move it into a set.
                let tag = single.take();
                if tag == value {
                    *self = Self::Single(value);
                    true
                } else {
                    *self = Self::Set(IndexSet::from([tag, value]));
                    false
                }
            }
            Self::Set(set) => {
                let (index, result) = set.insert_full(value);
                if !result {
                    // The value was already in the set, so move it to the last position.
                    set.move_index(index, set.len() - 1);
                }
                result
            }
        }
    }

    pub fn iter(&self) -> TagValueRefIter<'_> {
        self.into_iter()
    }
}

impl IntoIterator for TagValueSet {
    type IntoIter = TagValueIntoIter;
    type Item = TagValue;

    fn into_iter(self) -> Self::IntoIter {
        match self {
            Self::Empty => TagValueIntoIter::Empty,
            Self::Single(tag) => TagValueIntoIter::Single(tag),
            Self::Set(set) => TagValueIntoIter::Set(set.into_iter()),
        }
    }
}

impl<'a> IntoIterator for &'a TagValueSet {
    type IntoIter = TagValueRefIter<'a>;
    type Item = TagValueRef<'a>;

    fn into_iter(self) -> Self::IntoIter {
        match self {
            TagValueSet::Empty => TagValueRefIter::Empty,
            TagValueSet::Single(tag) => TagValueRefIter::Single(tag),
            TagValueSet::Set(set) => TagValueRefIter::Set(set.into_iter()),
        }
    }
}

// The impl for `Hash` here follows the guarantees for the derived `PartialEq`, The resulting hash
// will always be the same if the contents compare equal, so we can ignore the clippy lint.
#[allow(clippy::derived_hash_with_manual_eq)]
impl Hash for TagValueSet {
    fn hash<H: Hasher>(&self, hasher: &mut H) {
        match self {
            Self::Empty => 0_u8.hash(hasher),
            Self::Single(tag) => tag.hash(hasher),
            Self::Set(set) => {
                // Hash each contained value individually and then combine the hash values using
                // exclusive-or. This results in the same value no matter what order the storage order.
                let combined = set
                    .iter()
                    .map(|tag| {
                        let mut hasher = DefaultHasher::default();
                        tag.hash(&mut hasher);
                        hasher.finish()
                    })
                    .reduce(|a, b| a ^ b);
                combined.hash(hasher);
            }
        }
    }
}

impl Ord for TagValueSet {
    fn cmp(&self, that: &Self) -> Ordering {
        // TODO: This will give wrong answers much of the time when the set has more than one item,
        // but comparing hash sets for ordering is non-trivial and this at least gives _an_ answer.
        // This is required to provide an ordering on the metric series, which is only used by the
        // metrics sink buffer `sort_for_compression` and is hard to emulate there.
        self.as_single().cmp(&that.as_single())
    }
}

impl PartialOrd for TagValueSet {
    fn partial_cmp(&self, that: &Self) -> Option<Ordering> {
        Some(self.cmp(that))
    }
}

impl<const N: usize> From<[String; N]> for TagValueSet {
    fn from(values: [String; N]) -> Self {
        // See logic in `TagValueSet::insert` to why we can't just use `Self(values.into())`
        let mut result = Self::default();
        for value in values {
            result.insert(TagValue::Value(value));
        }
        result
    }
}

impl<const N: usize> From<[TagValue; N]> for TagValueSet {
    fn from(values: [TagValue; N]) -> Self {
        values.into_iter().collect()
    }
}

impl From<Vec<String>> for TagValueSet {
    fn from(values: Vec<String>) -> Self {
        let mut result = Self::default();
        for value in values {
            result.insert(TagValue::Value(value));
        }
        result
    }
}

impl From<Vec<TagValue>> for TagValueSet {
    fn from(values: Vec<TagValue>) -> Self {
        values.into_iter().collect()
    }
}

impl FromIterator<TagValue> for TagValueSet {
    fn from_iter<T: IntoIterator<Item = TagValue>>(values: T) -> Self {
        // See logic in `TagValueSet::insert` to why we can't just use `Self(values.into())`
        let mut result = Self::default();
        for value in values {
            result.insert(value);
        }
        result
    }
}

impl FromIterator<String> for TagValueSet {
    fn from_iter<T: IntoIterator<Item = String>>(values: T) -> Self {
        // See logic in `TagValueSet::insert` to why we can't just use `Self(values.into())`
        let mut result = Self::default();
        for value in values {
            result.insert(Some(value));
        }
        result
    }
}

pub enum TagValueIntoIter {
    Empty,
    Single(TagValue),
    Set(<IndexSet<TagValue> as IntoIterator>::IntoIter),
}

impl Iterator for TagValueIntoIter {
    type Item = TagValue;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Empty => None,
            Self::Single(single) => {
                let value = single.take();
                *self = Self::Empty;
                Some(value)
            }
            Self::Set(set) => set.next(),
        }
    }
}

pub enum TagValueRefIter<'a> {
    Empty,
    Single(&'a TagValue),
    Set(<&'a IndexSet<TagValue> as IntoIterator>::IntoIter),
}

impl<'a> Iterator for TagValueRefIter<'a> {
    type Item = TagValueRef<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Empty => None,
            Self::Single(single) => {
                let result = single.as_option();
                *self = Self::Empty;
                Some(result)
            }
            Self::Set(set) => set.next().map(TagValue::as_option),
        }
    }
}

impl ByteSizeOf for TagValueSet {
    fn allocated_bytes(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::Single(tag) => tag.allocated_bytes(),
            Self::Set(set) => set.allocated_bytes(),
        }
    }
}

/// Tag values for a metric series: a string, null, or an array of strings and nulls.
#[derive(Configurable, Deserialize, Serialize)]
// Preserve the existing deserialization error.
#[serde(
    untagged,
    expecting = "data did not match any variant of untagged enum Variants"
)]
enum TagValueSetRepr {
    /// A single string tag value.
    #[configurable(metadata(serde::string_only))]
    String(String),
    /// A single bare tag.
    Null,
    /// Multiple tag values, deduplicated after deserialization.
    Array(Vec<TagValue>),
}

impl From<TagValueSetRepr> for TagValueSet {
    fn from(value: TagValueSetRepr) -> Self {
        match value {
            TagValueSetRepr::String(s) => Self::from([s]),
            TagValueSetRepr::Null => Self::from([TagValue::Bare]),
            TagValueSetRepr::Array(a) => Self::from(a),
        }
    }
}

impl From<TagValueSet> for TagValueSetRepr {
    fn from(value: TagValueSet) -> Self {
        if value.len() == 1 {
            match value.into_iter().next().expect("set contains one tag") {
                TagValue::Bare => Self::Null,
                TagValue::Value(value) => Self::String(value),
            }
        } else {
            Self::Array(value.into_iter().collect())
        }
    }
}

impl Serialize for TagValueSet {
    fn serialize<S: Serializer>(&self, ser: S) -> Result<S::Ok, S::Error> {
        match self.len() {
            // Serialize a single tag as before.
            1 => match self.as_single() {
                Some(s) => ser.serialize_str(s),
                None => ser.serialize_none(),
            },
            // Serialize all other sizes (including empty tag sets) as arrays.
            len => {
                let mut ser = ser.serialize_seq(Some(len))?;
                for value in self {
                    ser.serialize_element(&value)?;
                }
                ser.end()
            }
        }
    }
}

/// Tags for a metric series.
///
/// Serialized, and described in configuration schemas, as a plain map of tag name to values.
#[derive(Clone, Default, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
pub struct MetricTags {
    map: BTreeMap<String, TagValueSet>,

    /// Cached `allocated_bytes` of `map`. Once known, every method that changes `map` keeps it
    /// up to date.
    #[serde(skip)]
    size: TagsSize,
}

// `Configurable` does not support `#[serde(transparent)]` with skipped fields, so it is
// implemented by hand to describe the map alone.
impl Configurable for MetricTags {
    // Same name as the derived implementation, so that schemas embedding the tags keep
    // referencing them by name.
    fn referenceable_name() -> Option<&'static str> {
        let self_type_name = std::any::type_name::<Self>();
        if self_type_name.starts_with(std::module_path!()) {
            Some(self_type_name)
        } else {
            Some(std::concat!(std::module_path!(), "::MetricTags"))
        }
    }

    fn metadata() -> Metadata {
        let mut metadata = BTreeMap::<String, TagValueSet>::metadata();
        metadata.set_description("Tags for a metric series.");
        metadata
    }

    fn validate_metadata(metadata: &Metadata) -> Result<(), GenerateError> {
        BTreeMap::<String, TagValueSet>::validate_metadata(metadata)
    }

    fn generate_schema(
        generator: &std::cell::RefCell<SchemaGenerator>,
    ) -> Result<SchemaObject, GenerateError> {
        BTreeMap::<String, TagValueSet>::generate_schema(generator)
    }
}

impl ToValue for MetricTags {
    fn to_value(&self) -> serde_json::Value {
        self.map.to_value()
    }
}

impl fmt::Debug for MetricTags {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("MetricTags").field(&self.map).finish()
    }
}

/// The cached allocated size of a [`MetricTags`], stored as `size + 1` so that `0` means unknown.
///
/// The size is derived from the tags, so it never takes part in comparisons or hashing. New tags
/// start with an unknown size, as measuring them once is cheaper than tracking their size while
/// they are built. Once measured, changes update the size instead of invalidating it.
///
/// It is filled through `&self` when the size is first computed, possibly from several threads at
/// once, but they all store the same value and writers hold `&mut`, so `Relaxed` is enough.
struct TagsSize(AtomicUsize);

impl TagsSize {
    const fn unknown() -> Self {
        Self(AtomicUsize::new(0))
    }

    fn load(&self) -> Option<usize> {
        self.0.load(atomic::Ordering::Relaxed).checked_sub(1)
    }

    fn store(&self, size: usize) {
        self.0.store(size + 1, atomic::Ordering::Relaxed);
    }

    fn is_known(&mut self) -> bool {
        *self.0.get_mut() != 0
    }

    /// Applies `f` to the size, if it is known.
    fn update(&mut self, f: impl FnOnce(usize) -> usize) {
        let cached = self.0.get_mut();
        if let Some(size) = cached.checked_sub(1) {
            *cached = f(size) + 1;
        }
    }
}

impl Default for TagsSize {
    fn default() -> Self {
        Self::unknown()
    }
}

impl Clone for TagsSize {
    fn clone(&self) -> Self {
        Self(AtomicUsize::new(self.0.load(atomic::Ordering::Relaxed)))
    }
}

impl PartialEq for TagsSize {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl Eq for TagsSize {}

impl PartialOrd for TagsSize {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for TagsSize {
    fn cmp(&self, _other: &Self) -> Ordering {
        Ordering::Equal
    }
}

impl Hash for TagsSize {
    fn hash<H: Hasher>(&self, _state: &mut H) {}
}

/// The allocated size of one tag in a [`MetricTags`], as counted by `BTreeMap::allocated_bytes`.
fn tag_size(name: &str, values: &TagValueSet) -> usize {
    mem::size_of::<String>() + name.len() + values.size_of()
}

impl MetricTags {
    /// Creates tags from a map, computing their size when it is first needed.
    pub(in crate::event) fn from_map(map: BTreeMap<String, TagValueSet>) -> Self {
        Self {
            map,
            size: TagsSize::unknown(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    pub fn as_option(self) -> Option<Self> {
        (!self.is_empty()).then_some(self)
    }

    /// Iterates over all the tag value sets
    pub fn iter_sets(&self) -> impl Iterator<Item = (&str, &TagValueSet)> {
        self.map.iter().map(|(key, value)| (key.as_str(), value))
    }

    /// Iterates over all the tag value sets, consuming the tags.
    pub fn into_iter_sets(self) -> impl Iterator<Item = (String, TagValueSet)> {
        self.map.into_iter()
    }

    /// Iterate over references to all values of each tag.
    pub fn iter_all(&self) -> impl Iterator<Item = (&str, TagValueRef<'_>)> {
        self.map
            .iter()
            .flat_map(|(name, tags)| tags.iter().map(|tag| (name.as_ref(), tag)))
    }

    /// Iterate over references to a single value of each tag.
    pub fn iter_single(&self) -> impl Iterator<Item = (&str, &str)> {
        self.map
            .iter()
            .filter_map(|(name, tags)| tags.as_single().map(|tag| (name.as_ref(), tag)))
    }

    /// Iterate over all values of each tag.
    pub fn into_iter_all(self) -> impl Iterator<Item = (String, TagValue)> {
        self.map
            .into_iter()
            .flat_map(|(name, tags)| tags.into_iter().map(move |tag| (name.clone(), tag)))
    }

    /// Iterate over a single value of each tag.
    pub fn into_iter_single(self) -> impl Iterator<Item = (String, String)> {
        self.map
            .into_iter()
            .filter_map(|(name, tags)| tags.into_single().map(|tag| (name, tag)))
    }

    pub fn contains_key(&self, name: &str) -> bool {
        self.map.contains_key(name)
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.map.get(name).and_then(TagValueSet::as_single)
    }

    /// Add a value to a tag. This does not replace any existing tags unless the value is a
    /// duplicate.
    #[inline]
    pub fn insert(&mut self, name: String, value: impl Into<TagValue>) {
        if self.size.is_known() {
            self.insert_sized(name, value.into());
        } else {
            self.map.entry(name).or_default().insert(value.into());
        }
    }

    /// Kept out of line so that `insert` stays small for tags that were never measured, such as
    /// those being built by a source.
    #[inline(never)]
    fn insert_sized(&mut self, name: String, value: TagValue) {
        match self.map.entry(name) {
            Entry::Vacant(entry) => {
                let key_size = mem::size_of::<String>() + entry.key().len();
                let values = entry.insert(TagValueSet::default());
                values.insert(value);
                let size = key_size + values.size_of();
                self.size.update(|total| total + size);
            }
            Entry::Occupied(mut entry) => {
                let before = entry.get().size_of();
                entry.get_mut().insert(value);
                let after = entry.get().size_of();
                self.size.update(|total| total + after - before);
            }
        }
    }

    /// Replace all the values of a tag with a single value.
    pub fn replace(&mut self, name: String, value: impl Into<TagValue>) -> Option<String> {
        self.insert_set(name, TagValueSet::from([value.into()]))
            .and_then(TagValueSet::into_single)
    }

    pub fn set_multi_value(&mut self, name: String, values: impl IntoIterator<Item = TagValue>) {
        self.insert_set(name, TagValueSet::from_iter(values));
    }

    /// Sets all the values of a tag, returning the previous ones.
    fn insert_set(&mut self, name: String, values: TagValueSet) -> Option<TagValueSet> {
        if !self.size.is_known() {
            return self.map.insert(name, values);
        }
        let size = tag_size(&name, &values);
        let key_size = mem::size_of::<String>() + name.len();
        let previous = self.map.insert(name, values);
        let previous_size = previous.as_ref().map_or(0, |set| key_size + set.size_of());
        self.size.update(|total| total + size - previous_size);
        previous
    }

    pub fn remove(&mut self, name: &str) -> Option<String> {
        self.remove_set(name).and_then(TagValueSet::into_single)
    }

    /// Remove a tag and return its full [`TagValueSet`], preserving all values rather than reducing
    /// to a single string like [`Self::remove`].
    pub fn remove_set(&mut self, name: &str) -> Option<TagValueSet> {
        let removed = self.map.remove(name)?;
        if self.size.is_known() {
            let size = tag_size(name, &removed);
            self.size.update(|total| total - size);
        }
        Some(removed)
    }

    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.map.keys().map(String::as_str)
    }

    pub fn extend(&mut self, tags: impl IntoIterator<Item = (String, String)>) {
        for (key, value) in tags {
            self.insert(key, TagValue::Value(value));
        }
    }

    /// Keeps only the tags for which `f` returns `true`. `f` may also change the values it keeps.
    pub fn retain(&mut self, mut f: impl FnMut(&str, &mut TagValueSet) -> bool) {
        // `f` can change any value, so recompute the size of the kept tags in the same pass.
        let mut size = 0;
        self.map.retain(|key, values| {
            let keep = f(key.as_str(), values);
            if keep {
                size += tag_size(key, values);
            }
            keep
        });
        self.size.store(size);
    }

    /// Reduces all the tag values to their single value, discarding any for which that value would
    /// be null.
    pub(super) fn reduce_to_single(&mut self) {
        self.retain(|_, values| {
            values.reduce_to_simple();
            !values.is_empty()
        });
    }
}

impl From<BTreeMap<String, String>> for MetricTags {
    fn from(tags: BTreeMap<String, String>) -> Self {
        tags.into_iter().collect()
    }
}

impl From<BTreeMap<String, TagValue>> for MetricTags {
    fn from(tags: BTreeMap<String, TagValue>) -> Self {
        tags.into_iter().collect()
    }
}

impl<const N: usize> From<[(String, String); N]> for MetricTags {
    fn from(tags: [(String, String); N]) -> Self {
        tags.into_iter().collect()
    }
}

impl FromIterator<(String, String)> for MetricTags {
    fn from_iter<T: IntoIterator<Item = (String, String)>>(tags: T) -> Self {
        // New tags have an unknown size, so build the map directly.
        let mut map = BTreeMap::<String, TagValueSet>::new();
        for (key, value) in tags {
            map.entry(key).or_default().insert(TagValue::Value(value));
        }
        Self::from_map(map)
    }
}

impl FromIterator<(String, TagValue)> for MetricTags {
    fn from_iter<T: IntoIterator<Item = (String, TagValue)>>(tags: T) -> Self {
        let mut map = BTreeMap::<String, TagValueSet>::new();
        for (key, value) in tags {
            map.entry(key).or_default().insert(value);
        }
        Self::from_map(map)
    }
}

impl ByteSizeOf for MetricTags {
    fn allocated_bytes(&self) -> usize {
        self.size.load().unwrap_or_else(|| {
            let size = self.map.allocated_bytes();
            self.size.store(size);
            size
        })
    }
}

#[cfg(test)]
mod test_support {
    use std::collections::HashSet;

    use quickcheck::{Arbitrary, Gen};

    use super::{BTreeMap, MetricTags, TagValue, TagValueSet};

    impl Arbitrary for TagValue {
        fn arbitrary(g: &mut Gen) -> Self {
            Self::from(Option::<String>::arbitrary(g))
        }
    }

    impl Arbitrary for TagValueSet {
        fn arbitrary(g: &mut Gen) -> Self {
            HashSet::<TagValue>::arbitrary(g).into_iter().collect()
        }
    }

    impl Arbitrary for MetricTags {
        fn arbitrary(g: &mut Gen) -> Self {
            Self::from_map(BTreeMap::arbitrary(g))
        }

        fn shrink(&self) -> Box<dyn Iterator<Item = Self>> {
            Box::new(self.map.shrink().map(Self::from_map))
        }
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use serde_json::{Value, json};
    use vector_config::{
        ToValue,
        constants::{DOCS_META_ENUM_TAGGING, SERDE_STRING_ONLY},
        schema::generate_root_schema,
    };

    use super::*;

    fn make_tags(pairs: &[(&str, &str)]) -> MetricTags {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn remove_set_returns_full_value_set() {
        let mut tags = MetricTags::default();
        tags.insert("k".to_string(), TagValue::Value("a".to_string()));
        tags.insert("k".to_string(), TagValue::Value("b".to_string()));

        let removed = tags.remove_set("k").expect("tag should exist");
        assert_eq!(removed.len(), 2);
        assert!(removed.contains(&TagValue::Value("a".to_string())));
        assert!(removed.contains(&TagValue::Value("b".to_string())));
        assert!(!tags.contains_key("k"));
    }

    #[test]
    fn remove_set_missing_returns_none() {
        let mut tags = make_tags(&[("a", "1")]);
        assert!(tags.remove_set("missing").is_none());
        assert!(tags.contains_key("a"));
    }

    #[test]
    fn single_bare_tag_value_set_json_roundtrip() {
        let value = TagValueSet::from([TagValue::Bare]);

        let encoded = serde_json::to_string(&value).unwrap();
        let decoded: TagValueSet = serde_json::from_str(&encoded).unwrap();

        assert_eq!(encoded, "null");
        assert_eq!(decoded, value);
    }

    #[test]
    fn tag_value_set_schema_describes_scalar_or_array_inputs_without_uniqueness() {
        let schema = serde_json::to_value(generate_root_schema::<MetricTags>().unwrap()).unwrap();
        let set = &schema["additionalProperties"];
        let variants = set["oneOf"]
            .as_array()
            .unwrap_or_else(|| panic!("missing tag set alternatives in {schema:#}"));
        assert_eq!(variants.len(), 3);
        assert_eq!(set["_metadata"][DOCS_META_ENUM_TAGGING], "untagged");

        let single = &variants[0];
        assert_eq!(single["type"], "string");
        assert_eq!(single["_metadata"][SERDE_STRING_ONLY], true);
        assert_eq!(variants[1]["type"], "null");
        let array = &variants[2];
        assert_eq!(array["type"], "array");
        assert_ne!(array.get("uniqueItems"), Some(&Value::Bool(true)));

        let tag = &array["items"];
        let values = tag["oneOf"].as_array().unwrap();
        assert_eq!(values.len(), 2);
        assert_eq!(values[0]["type"], "null");
        assert_eq!(values[1]["type"], "string");
        assert_eq!(values[1]["_metadata"][SERDE_STRING_ONLY], true);
    }

    #[test]
    fn tag_value_set_rejects_non_tag_inputs_with_existing_error() {
        for input in [
            json!(true),
            json!(42),
            json!({"Single": "hello"}),
            json!([42]),
            json!(["hello", false]),
            json!([["hello"]]),
        ] {
            let error = serde_json::from_value::<TagValueSet>(input).unwrap_err();
            assert_eq!(
                error.to_string(),
                "data did not match any variant of untagged enum Variants"
            );
        }
    }

    #[test]
    fn tag_value_set_schema_defaults_preserve_existing_serialization() {
        struct Case {
            name: &'static str,
            input: Value,
            serialized: Value,
        }

        for case in [
            Case {
                name: "string",
                input: json!("hello"),
                serialized: json!("hello"),
            },
            Case {
                name: "null-looking string",
                input: json!("null"),
                serialized: json!("null"),
            },
            Case {
                name: "storage variant name",
                input: json!("Empty"),
                serialized: json!("Empty"),
            },
            Case {
                name: "bare tag",
                input: Value::Null,
                serialized: Value::Null,
            },
            Case {
                name: "empty set",
                input: json!([]),
                serialized: json!([]),
            },
            Case {
                name: "singleton array",
                input: json!(["hello"]),
                serialized: json!("hello"),
            },
            Case {
                name: "duplicate values",
                input: json!(["hello", "hello", null, null]),
                serialized: json!(["hello", null]),
            },
        ] {
            let tags: TagValueSet = serde_json::from_value(case.input).unwrap();
            assert_eq!(tags.to_value(), case.serialized, "{}", case.name);
            assert_eq!(
                serde_json::to_value(&tags).unwrap(),
                case.serialized,
                "{}",
                case.name
            );
            assert_eq!(
                serde_json::from_value::<TagValueSet>(case.serialized).unwrap(),
                tags,
                "{}",
                case.name
            );
        }
    }

    proptest! {
        #[test]
        fn tag_value_set_representation_matches_streaming_serializer(value: TagValueSet) {
            let expected = serde_json::to_value(&value).unwrap();
            let representation = TagValueSetRepr::from(value);
            prop_assert_eq!(serde_json::to_value(representation).unwrap(), expected);
        }

        #[test]
        fn reduces_set_to_simple(mut values: TagValueSet) {
            values.reduce_to_simple();
            assert!(values.is_empty() || (values.len() == 1 && values.as_single().is_some()));
        }

        #[test]
        fn reduces_tags_to_single(mut tags: MetricTags) {
            tags.reduce_to_single();
            for (_, values) in tags.iter_sets() {
                assert!(values.is_empty() || (values.len() == 1 && values.as_single().is_some()));
            }
        }

        #[test]
        fn eq_implies_hash_matches_proptest(values1: TagValueSet, values2: TagValueSet) {
            fn hash<T: Hash>(values: &T) -> u64 {
                let mut hasher = DefaultHasher::default();
                values.hash(&mut hasher);
                hasher.finish()
            }
            if values1 == values2{
                assert_eq!(hash(&values1), hash(&values2));
            }
        }

        fn tag_value_nonbare_set_checks(values: Vec<String>, addition: String) {
            let mut set = TagValueSet::from(values.clone());
            assert_eq!(set.is_empty(), values.is_empty());
            // All input values are contained in the set.
            assert!(values.iter().all(|v| set.contains(&TagValue::Value(v.clone()))));
            // All set values were in the input.
            assert!(set.iter().all(
                |s| values.contains(&s.expect("must not contain bare tags").into())
            ));
            // Critical: the "single value" of the set is the last value added.
            assert_eq!(set.as_single(), values.last().map(String::as_str));

            let start_len = set.len();

            // Is the input value set unique?
            if values
                .iter()
                .enumerate()
                .any(|(i, v1)| values[i + 1..].iter().any(|v2| v1 == v2))
            {
                // Input values are not unique, so the resulting set will be shorter.
                assert!(start_len < values.len());
            } else {
                // All input values were unique, so the resulting set will have all of them.
                assert_eq!(start_len, values.len());

                if let Some(first) = values.first() {
                    // Check that re-adding the last value doesn't change the set.
                    set.insert(TagValue::Value(values.last().unwrap().clone()));
                    assert_eq!(set.len(), start_len);
                    assert_eq!(set.as_single(), values.last().map(String::as_str));

                    // But re-adding the first value makes it the last.
                    set.insert(TagValue::Value(first.clone()));
                    assert_eq!(set.len(), start_len);
                    assert_eq!(set.as_single(), Some(first.as_str()));
                }
            }

            let new_addition = !values.iter().any(|v| v == &addition);
            let addition=TagValue::Value(addition);
            assert_eq!(new_addition, !set.contains(&addition));
            set.insert(addition.clone());
            assert!(set.contains(&addition));

            // If the addition wasn't in the start set, it will increase the length.
            assert_eq!(set.len(), start_len + usize::from(new_addition));
            // The "single" value will match the addition.
            assert_eq!(set.as_single(), addition.as_option());
        }

        #[test]
        fn tag_value_set_checks(values: Vec<TagValue>, addition: TagValue) {
            let mut set = TagValueSet::from(values.clone());
            assert_eq!(set.is_empty(), values.is_empty());
            // All input values are contained in the set.
            assert!(values.iter().all(|v| set.contains(v)));
            // All set values were in the input.
            assert!(set.iter().all(|s| values.contains(&TagValue::from(s.map(str::to_string)))));
            // Critical: the "single value" of the set is the last value added.
            let last_value = values.iter().rfind(|v| v.is_value());
            if let Some(last) = &last_value {
                assert_eq!(set.as_single(), last.as_option());
            }

            let start_len = set.len();

            // Is the input value set unique?
            if values
                .iter()
                .enumerate()
                .any(|(i, v1)| values[i + 1..].iter().any(|v2| v1 == v2))
            {
                // Input values are not unique, so the resulting set will be shorter.
                assert!(start_len < values.len());
            } else {
                // All input values were unique, so the resulting set will have all of them.
                assert_eq!(start_len, values.len());

                if let Some(first) = values.first() {
                    // Check that re-adding the last value doesn't change the set.
                    set.insert(values.last().unwrap().clone());
                    assert_eq!(set.len(), start_len);
                    if let Some(last) = &last_value {
                        assert_eq!(set.as_single(), last.as_option());
                    }

                    // But re-adding the first value makes it the last.
                    set.insert(first.clone());
                    assert_eq!(set.len(), start_len);
                    // And it shows up as the single value if it was not bare.
                    if let TagValue::Value(first) = first {
                        assert_eq!(set.as_single(), Some(first.as_str()));
                    }
                }
            }

            let new_addition = !values.iter().any(|v| v == &addition);
            assert_eq!(new_addition, !set.contains(&addition));
            set.insert(addition.clone());
            assert!(set.contains(&addition));

            // If the addition wasn't in the start set, it will increase the length.
            assert_eq!(set.len(), start_len + usize::from(new_addition));
            // The "single" value will match the addition.
            if addition.is_value() {
                assert_eq!(set.as_single(), addition.as_option());
            }
        }
    }

    /// Whether the cached size is known and matches a fresh computation.
    fn assert_size_cached(tags: &MetricTags, context: &str) {
        assert_eq!(
            tags.size.load(),
            Some(tags.map.allocated_bytes()),
            "wrong cached size after `{context}`"
        );
    }

    #[test]
    fn new_tags_are_measured_once() {
        let tags = make_tags(&[("a", "1"), ("b", "2"), ("a", "3")]);
        assert_eq!(tags.size.load(), None);
        assert_eq!(tags.allocated_bytes(), tags.map.allocated_bytes());
        assert_size_cached(&tags, "allocated_bytes");
    }

    #[test]
    fn tags_size_is_kept_up_to_date_by_mutations() {
        #[allow(clippy::type_complexity)]
        let mutations: Vec<(&str, Box<dyn Fn(&mut MetricTags)>)> = vec![
            ("insert_new", Box::new(|t| t.insert("new".into(), "value"))),
            (
                "insert_existing",
                Box::new(|t| t.insert("a".into(), "another")),
            ),
            ("insert_duplicate", Box::new(|t| t.insert("a".into(), "1"))),
            (
                "insert_bare",
                Box::new(|t| t.insert("a".into(), TagValue::Bare)),
            ),
            (
                "replace_new",
                Box::new(|t| _ = t.replace("new".into(), "value")),
            ),
            (
                "replace_existing",
                Box::new(|t| _ = t.replace("a".into(), "longer value")),
            ),
            (
                "set_multi_value",
                Box::new(|t| t.set_multi_value("b".into(), [TagValue::from("x"), TagValue::Bare])),
            ),
            ("remove", Box::new(|t| _ = t.remove("a"))),
            ("remove_missing", Box::new(|t| _ = t.remove("missing"))),
            ("remove_set", Box::new(|t| _ = t.remove_set("c"))),
            (
                "extend",
                Box::new(|t| t.extend([("a".into(), "4".into()), ("d".into(), "5".into())])),
            ),
            ("retain", Box::new(|t| t.retain(|key, _| key != "b"))),
            (
                "retain_mutating",
                Box::new(|t| {
                    t.retain(|_, values| {
                        values.insert(TagValue::from("added"));
                        true
                    });
                }),
            ),
            ("reduce_to_single", Box::new(MetricTags::reduce_to_single)),
        ];

        for (name, mutate) in mutations {
            let mut tags = make_tags(&[("a", "1"), ("b", "2"), ("c", "3")]);
            tags.insert("c".into(), TagValue::Bare);
            // Measure once, so that mutations update the cached size.
            _ = tags.allocated_bytes();
            mutate(&mut tags);
            assert_size_cached(&tags, name);
        }
    }

    #[test]
    fn tags_of_unknown_size_are_measured_on_demand() {
        let mut tags = MetricTags::from_map(make_tags(&[("a", "1"), ("b", "2")]).map);
        assert_eq!(tags.size.load(), None);

        // Mutations keep the size unknown rather than guessing it.
        tags.insert("c".into(), "3");
        assert_eq!(tags.size.load(), None);

        assert_eq!(tags.allocated_bytes(), tags.map.allocated_bytes());
        assert_size_cached(&tags, "allocated_bytes");
    }

    #[test]
    fn tags_size_does_not_affect_equality_or_hashing() {
        let measured = make_tags(&[("a", "1"), ("b", "2")]);
        _ = measured.allocated_bytes();
        let unmeasured = MetricTags::from_map(measured.map.clone());
        assert_ne!(measured.size.load(), unmeasured.size.load());

        let hash = |tags: &MetricTags| {
            let mut hasher = DefaultHasher::new();
            tags.hash(&mut hasher);
            hasher.finish()
        };
        assert_eq!(measured, unmeasured);
        assert_eq!(measured.cmp(&unmeasured), Ordering::Equal);
        assert_eq!(hash(&measured), hash(&unmeasured));
    }

    #[test]
    fn tags_keep_the_derived_schema_reference_name() {
        // Schemas embedding the tags reference them by this name.
        assert_eq!(
            MetricTags::referenceable_name(),
            Some("vector_core::event::metric::tags::MetricTags")
        );
    }

    #[test]
    fn tags_serialize_as_a_plain_map() {
        let tags = make_tags(&[("a", "1"), ("b", "2")]);
        let encoded = serde_json::to_value(&tags).unwrap();
        assert_eq!(encoded, json!({"a": "1", "b": "2"}));

        let decoded: MetricTags = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, tags);
        assert_eq!(decoded.allocated_bytes(), tags.map.allocated_bytes());
    }
}
