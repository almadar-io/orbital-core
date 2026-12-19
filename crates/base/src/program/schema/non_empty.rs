//! Text that is never empty, and the serde validators that refuse an empty or malformed program string at parse.

#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use serde::de::{self, Unexpected};
use serde::{Deserialize, Deserializer, Serialize};

const EXPECTED: &str = "a non-empty string";

/// A refused empty string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EmptyText;

impl core::fmt::Display for EmptyText {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "an empty string is not a valid value, expected {EXPECTED}")
    }
}

impl std::error::Error for EmptyText {}

/// A string with at least one character. There is no `Default` and no infallible `From<String>`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(transparent)]
pub struct NonEmptyText(String);

impl NonEmptyText {
    pub fn new(text: String) -> Result<Self, EmptyText> {
        if text.is_empty() {
            Err(EmptyText)
        } else {
            Ok(Self(text))
        }
    }

    /// A name written in the source code; an empty one is a programming error.
    pub fn lit(text: &'static str) -> Self {
        assert!(!text.is_empty(), "NonEmptyText::lit given an empty literal");
        Self(text.to_string())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_string(self) -> String {
        self.0
    }
}

impl<'de> Deserialize<'de> for NonEmptyText {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::new(text).map_err(|_| de::Error::invalid_value(Unexpected::Str(""), &EXPECTED))
    }
}

impl core::ops::Deref for NonEmptyText {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for NonEmptyText {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl core::borrow::Borrow<str> for NonEmptyText {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl core::fmt::Display for NonEmptyText {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(&self.0)
    }
}

impl PartialEq<str> for NonEmptyText {
    fn eq(&self, other: &str) -> bool {
        self.0 == other
    }
}

impl PartialEq<&str> for NonEmptyText {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

impl PartialEq<String> for NonEmptyText {
    fn eq(&self, other: &String) -> bool {
        &self.0 == other
    }
}

impl PartialEq<NonEmptyText> for String {
    fn eq(&self, other: &NonEmptyText) -> bool {
        self == &other.0
    }
}

impl PartialEq<NonEmptyText> for &str {
    fn eq(&self, other: &NonEmptyText) -> bool {
        *self == other.0
    }
}

impl TryFrom<String> for NonEmptyText {
    type Error = EmptyText;
    fn try_from(text: String) -> Result<Self, EmptyText> {
        Self::new(text)
    }
}

impl TryFrom<&str> for NonEmptyText {
    type Error = EmptyText;
    fn try_from(text: &str) -> Result<Self, EmptyText> {
        Self::new(text.to_string())
    }
}

impl From<NonEmptyText> for String {
    fn from(text: NonEmptyText) -> String {
        text.0
    }
}

/// The list holds at least one item (an absent list stays absent).
pub fn deserialize_non_empty_list_opt<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<NonEmptyText>>, D::Error> {
    let items = Option::<Vec<NonEmptyText>>::deserialize(deserializer)?;
    if items.as_ref().is_some_and(Vec::is_empty) {
        return Err(de::Error::invalid_length(0, &"a list with at least one item"));
    }
    Ok(items)
}

/// Non-empty and PascalCase (an uppercase ASCII first character, then ASCII alphanumerics).
pub fn deserialize_pascal_name<'de, D: Deserializer<'de>>(deserializer: D) -> Result<NonEmptyText, D::Error> {
    let name = NonEmptyText::deserialize(deserializer)?;
    if !super::behavior_value::is_pascal(name.as_str()) {
        return Err(de::Error::invalid_value(Unexpected::Str(name.as_str()), &"a PascalCase name"));
    }
    Ok(name)
}

pub fn deserialize_absolute_url_opt<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    let Some(text) = Option::<String>::deserialize(deserializer)? else {
        return Ok(None);
    };
    url::Url::parse(&text).map_err(|e| de::Error::custom(format!("'{text}' is not an absolute URL ({e})")))?;
    Ok(Some(text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[derive(Debug, Deserialize)]
    struct Text {
        #[allow(dead_code)]
        v: NonEmptyText,
    }

    #[derive(Debug, Deserialize)]
    struct Validated {
        #[serde(default, deserialize_with = "deserialize_non_empty_list_opt")]
        #[allow(dead_code)]
        roles: Option<Vec<NonEmptyText>>,
    }

    #[derive(Debug, Deserialize)]
    struct Named {
        #[serde(deserialize_with = "deserialize_pascal_name")]
        #[allow(dead_code)]
        alias: NonEmptyText,
    }

    #[test]
    fn an_empty_string_is_refused_naming_the_value() {
        let err = crate::json_value::from_json_str::<Text>(r#"{"v":""}"#).unwrap_err().to_string();
        assert!(err.contains(r#"invalid value: string "", expected a non-empty string"#), "{err}");
        assert!(NonEmptyText::new(String::new()).is_err());
    }

    #[test]
    fn a_non_empty_value_round_trips_as_a_plain_string() {
        let text: NonEmptyText = crate::json_value::from_json_str("\"abc\"").unwrap();
        assert_eq!(serde_json::to_string(&text).unwrap(), "\"abc\"");
        assert_eq!(text, "abc");
        assert_eq!(&*text, "abc");
        let mut by_text: HashMap<String, u8> = HashMap::new();
        by_text.insert("abc".into(), 1);
        assert_eq!(by_text.get(&*text), Some(&1));
    }

    #[test]
    fn the_roles_list_refuses_an_empty_list_and_empty_items() {
        assert!(crate::json_value::from_json_str::<Validated>(r#"{"roles":[]}"#).is_err());
        assert!(crate::json_value::from_json_str::<Validated>(r#"{"roles":["a",""]}"#).is_err());
        assert!(crate::json_value::from_json_str::<Validated>(r#"{"roles":["a"]}"#).is_ok());
        assert!(crate::json_value::from_json_str::<Validated>("{}").is_ok());
    }

    #[test]
    fn a_pascal_name_is_required() {
        assert!(crate::json_value::from_json_str::<Named>(r#"{"alias":"Todo"}"#).is_ok());
        assert!(crate::json_value::from_json_str::<Named>(r#"{"alias":"todo"}"#).is_err());
        let err = crate::json_value::from_json_str::<Named>(r#"{"alias":""}"#).unwrap_err().to_string();
        assert!(err.contains("expected a non-empty string"), "{err}");
    }
}
