//! The payload of a list value: boxed `Value`s, or a packed run of numbers that reads as the same boxed list.
//! There is no boxed view of a packed list: readers take a [`ListView`], writers name the conversion they want.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use crate::value::Value;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::borrow::Cow;

#[derive(Debug, Clone)]
enum Repr {
    Boxed(Vec<Value>),
    F64(Vec<f64>),
    I64(Vec<i64>),
}

impl Default for Repr {
    fn default() -> Self {
        Repr::Boxed(Vec::new())
    }
}

/// A list's elements.
#[derive(Debug, Clone, Default)]
pub struct ArrayData {
    repr: Repr,
}

/// A borrowed read of a list, whatever its representation.
#[derive(Debug, Clone, Copy)]
pub enum ListView<'a> {
    Boxed(&'a [Value]),
    F64(&'a [f64]),
    I64(&'a [i64]),
}

/// The elements of a [`ListView`], boxed ones borrowed and packed ones made on the way.
#[derive(Debug, Clone)]
pub struct ListIter<'a> {
    view: ListView<'a>,
    at: usize,
    end: usize,
}

impl<'a> Iterator for ListIter<'a> {
    type Item = Cow<'a, Value>;
    fn next(&mut self) -> Option<Self::Item> {
        (self.at < self.end).then(|| {
            let item = self.view.element(self.at);
            self.at += 1;
            item
        })
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        let left = self.end - self.at;
        (left, Some(left))
    }
    fn nth(&mut self, n: usize) -> Option<Self::Item> {
        self.at = self.at.saturating_add(n).min(self.end);
        self.next()
    }
}

impl ExactSizeIterator for ListIter<'_> {}

impl<'a> DoubleEndedIterator for ListIter<'a> {
    fn next_back(&mut self) -> Option<Self::Item> {
        (self.at < self.end).then(|| {
            self.end -= 1;
            self.view.element(self.end)
        })
    }
}

impl<'a> ListView<'a> {
    pub fn len(&self) -> usize {
        match self {
            ListView::Boxed(items) => items.len(),
            ListView::F64(items) => items.len(),
            ListView::I64(items) => items.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn element(&self, at: usize) -> Cow<'a, Value> {
        match *self {
            ListView::Boxed(items) => Cow::Borrowed(&items[at]),
            ListView::F64(items) => Cow::Owned(Value::Number(items[at])),
            ListView::I64(items) => Cow::Owned(Value::Int(items[at])),
        }
    }

    pub fn get(&self, at: usize) -> Option<Cow<'a, Value>> {
        (at < self.len()).then(|| self.element(at))
    }

    pub fn iter(&self) -> ListIter<'a> {
        ListIter { view: *self, at: 0, end: self.len() }
    }

    pub fn as_f64(&self) -> Option<&'a [f64]> {
        match *self {
            ListView::F64(items) => Some(items),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<&'a [i64]> {
        match *self {
            ListView::I64(items) => Some(items),
            _ => None,
        }
    }

    /// The elements as a `&[Value]` slice; `None` when the list is packed.
    pub fn as_boxed(&self) -> Option<&'a [Value]> {
        match *self {
            ListView::Boxed(items) => Some(items),
            _ => None,
        }
    }

    /// The elements as owned boxed values.
    pub fn to_vec(&self) -> Vec<Value> {
        self.iter().map(Cow::into_owned).collect()
    }
}

impl<'a> IntoIterator for ListView<'a> {
    type Item = Cow<'a, Value>;
    type IntoIter = ListIter<'a>;
    fn into_iter(self) -> ListIter<'a> {
        self.iter()
    }
}

impl ArrayData {
    pub fn f64(items: Vec<f64>) -> Self {
        ArrayData { repr: Repr::F64(items) }
    }

    pub fn i64(items: Vec<i64>) -> Self {
        ArrayData { repr: Repr::I64(items) }
    }

    pub fn view(&self) -> ListView<'_> {
        match &self.repr {
            Repr::Boxed(items) => ListView::Boxed(items),
            Repr::F64(items) => ListView::F64(items),
            Repr::I64(items) => ListView::I64(items),
        }
    }

    pub fn len(&self) -> usize {
        self.view().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn as_f64(&self) -> Option<&[f64]> {
        self.view().as_f64()
    }

    /// The elements as a slice for a reader that wants records or text: boxed, or empty. A packed list holding
    /// numbers is `None`, which such a reader reports as the wrong kind of element.
    pub fn as_boxed_or_empty(&self) -> Option<&[Value]> {
        self.as_boxed().or_else(|| self.is_empty().then_some(&[][..]))
    }

    /// The bytes the elements' allocation holds, spare capacity included.
    pub fn capacity_bytes(&self) -> usize {
        match &self.repr {
            Repr::Boxed(items) => items.capacity() * std::mem::size_of::<Value>(),
            Repr::F64(items) => items.capacity() * std::mem::size_of::<f64>(),
            Repr::I64(items) => items.capacity() * std::mem::size_of::<i64>(),
        }
    }

    pub fn as_i64(&self) -> Option<&[i64]> {
        self.view().as_i64()
    }

    pub fn as_boxed(&self) -> Option<&[Value]> {
        self.view().as_boxed()
    }

    /// The elements to write as boxed values: a packed list is converted first, and stays boxed.
    pub fn boxed_mut(&mut self) -> &mut Vec<Value> {
        if !matches!(self.repr, Repr::Boxed(_)) {
            self.repr = Repr::Boxed(self.view().to_vec());
        }
        match &mut self.repr {
            Repr::Boxed(items) => items,
            _ => unreachable!("a packed list was just made boxed"),
        }
    }

    /// The elements to write when they are boxed; a packed list holds no nodes, so it is left as it is.
    pub fn as_boxed_mut(&mut self) -> Option<&mut Vec<Value>> {
        match &mut self.repr {
            Repr::Boxed(items) => Some(items),
            _ => None,
        }
    }

    pub fn f64_mut(&mut self) -> Option<&mut Vec<f64>> {
        match &mut self.repr {
            Repr::F64(items) => Some(items),
            _ => None,
        }
    }

    pub fn i64_mut(&mut self) -> Option<&mut Vec<i64>> {
        match &mut self.repr {
            Repr::I64(items) => Some(items),
            _ => None,
        }
    }

    /// The elements as owned boxed values, moved out when already boxed.
    pub fn into_vec(self) -> Vec<Value> {
        match self.repr {
            Repr::Boxed(items) => items,
            Repr::F64(items) => items.into_iter().map(Value::Number).collect(),
            Repr::I64(items) => items.into_iter().map(Value::Int).collect(),
        }
    }
}

impl PartialEq for ArrayData {
    fn eq(&self, other: &Self) -> bool {
        match (&self.repr, &other.repr) {
            (Repr::Boxed(a), Repr::Boxed(b)) => a == b,
            (Repr::F64(a), Repr::F64(b)) => a == b,
            (Repr::I64(a), Repr::I64(b)) => a == b,
            _ => self.len() == other.len() && self.view().iter().zip(other.view().iter()).all(|(a, b)| a == b),
        }
    }
}

impl From<Vec<Value>> for ArrayData {
    fn from(items: Vec<Value>) -> Self {
        ArrayData { repr: Repr::Boxed(items) }
    }
}

impl From<ArrayData> for Vec<Value> {
    fn from(data: ArrayData) -> Self {
        data.into_vec()
    }
}

impl From<Vec<Value>> for crate::value::Shared<ArrayData> {
    fn from(items: Vec<Value>) -> Self {
        crate::value::Shared::new(items.into())
    }
}

impl FromIterator<Value> for ArrayData {
    fn from_iter<I: IntoIterator<Item = Value>>(iter: I) -> Self {
        iter.into_iter().collect::<Vec<_>>().into()
    }
}

impl IntoIterator for ArrayData {
    type Item = Value;
    type IntoIter = std::vec::IntoIter<Value>;
    fn into_iter(self) -> Self::IntoIter {
        self.into_vec().into_iter()
    }
}

impl Serialize for ArrayData {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        match &self.repr {
            Repr::Boxed(items) => items.serialize(serializer),
            Repr::F64(items) => {
                let mut seq = serializer.serialize_seq(Some(items.len()))?;
                items.iter().try_for_each(|x| seq.serialize_element(&Value::Number(*x)))?;
                seq.end()
            }
            Repr::I64(items) => {
                let mut seq = serializer.serialize_seq(Some(items.len()))?;
                items.iter().try_for_each(|i| seq.serialize_element(&Value::Int(*i)))?;
                seq.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for ArrayData {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Vec::<Value>::deserialize(deserializer).map(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value::Shared;

    fn json(v: &Value) -> String {
        serde_json::to_string(v).unwrap()
    }

    #[test]
    fn packed_lists_write_and_compare_as_their_boxed_twins() {
        let (f, i) = (Value::array(Shared::new(ArrayData::f64(vec![1.5, 2.0]))), Value::array(Shared::new(ArrayData::i64(vec![1, 2]))));
        let (bf, bi) = (Value::array(vec![Value::Number(1.5), Value::Number(2.0)]), Value::array(vec![Value::Int(1), Value::Int(2)]));
        assert_eq!(json(&f), json(&bf));
        assert_eq!(json(&i), json(&bi));
        assert_eq!(f, bf);
        assert_eq!(i, bi);
        assert_eq!(f, f.clone());
    }

    #[test]
    fn a_jump_in_a_list_answers_what_the_walk_answers() {
        let list = ArrayData::f64(vec![1.0, 2.0, 3.0, 4.0]);
        let mut it = list.view().iter();
        assert_eq!(it.nth(1).as_deref(), Some(&Value::Number(2.0)));
        assert_eq!(it.next().as_deref(), Some(&Value::Number(3.0)));
        assert!(it.nth(1).is_none());
        assert!(it.next().is_none());
        assert!(list.view().iter().nth(usize::MAX).is_none());
        assert_eq!(list.view().iter().skip(2).count(), 2);
    }

    #[test]
    fn writing_a_packed_list_boxes_it_and_keeps_elements() {
        let mut v = Value::array(Shared::new(ArrayData::i64(vec![1, 2])));
        v.as_list_mut().unwrap().boxed_mut().push(Value::Int(3));
        assert_eq!(v, Value::array(vec![Value::Int(1), Value::Int(2), Value::Int(3)]));
        assert!(v.as_list().unwrap().as_i64().is_none());
    }

    #[test]
    fn a_path_into_a_packed_list_reads_its_element() {
        let mut fields = crate::value::ValueMap::default();
        fields.insert("xs".to_string().into(), Value::array(Shared::new(ArrayData::f64(vec![1.5, 2.5]))));
        let v = Value::object(fields);
        assert_eq!(v.get_path("xs.1").as_deref(), Some(&Value::Number(2.5)));
        assert_eq!(v.get_path_owned("xs.1"), Some(Value::Number(2.5)));
        assert_eq!(v.get_path("xs.2").as_deref(), None, "control: past the end");
        assert_eq!(v.get_path("xs.1.k").as_deref(), None, "control: a number has no fields");
        assert!(matches!(v.get_path("xs"), Some(std::borrow::Cow::Borrowed(_))), "control: a held value is borrowed");
    }

    #[test]
    fn a_packed_list_round_trips_through_json() {
        let cases = [
            (Value::array(Shared::new(ArrayData::f64(vec![1.5, 2.0]))), Value::array(vec![Value::Number(1.5), Value::Number(2.0)])),
            (Value::array(Shared::new(ArrayData::i64(vec![1, 2]))), Value::array(vec![Value::Int(1), Value::Int(2)])),
        ];
        for (packed, boxed) in cases {
            let text = json(&packed);
            assert_eq!(text, json(&boxed));
            let back: Value = crate::json_value::from_json_str(&text).unwrap();
            assert_eq!(back, packed);
            assert_eq!(back, boxed);
        }
    }

    #[test]
    fn packed_ints_and_boxed_numbers_compare_as_values_do() {
        let packed = Value::array(Shared::new(ArrayData::i64(vec![1, 2])));
        let boxed_ints = Value::array(vec![Value::Int(1), Value::Int(2)]);
        let boxed_nums = Value::array(vec![Value::Number(1.0), Value::Number(2.0)]);
        assert_eq!(packed == boxed_nums, boxed_ints == boxed_nums);
        assert_eq!(boxed_nums == packed, boxed_nums == boxed_ints);
    }

    #[test]
    fn array_data_size_is_pinned() {
        // measured by reading: three Vec variants of 24 bytes each leave no shared niche, so 24 + a tag word = 32; confirm by running
        assert_eq!(std::mem::size_of::<ArrayData>(), 32);
    }

    #[test]
    fn value_stays_sixteen_bytes() {
        assert_eq!(std::mem::size_of::<Value>(), 16);
    }
}
