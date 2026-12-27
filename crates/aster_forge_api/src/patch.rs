//! Omitted/null/value semantics for typed PATCH fields.
use serde::Deserialize;
/// Three-state nullable field used by PATCH-style request DTOs.
///
/// `Absent` means the request omitted the field and the existing value should be preserved.
/// `Null` means the request explicitly supplied `null` and the existing value should be cleared.
/// `Value` means the request supplied a concrete replacement value.
///
/// The one field shape is the bare `NullablePatch<T>` with `#[serde(default)]`: the semantics
/// live in this `Deserialize` impl, so nothing per-field can be forgotten. A missing `default`
/// fails loudly on `{}`; an explicit JSON `null` deserializes to `Null`. The former
/// `Option<NullablePatch<T>>` + `deserialize_nullable_patch_option` shape was removed (#896):
/// serde's `Option` path intercepted the `null` before this impl ran, so a forgotten attribute
/// silently turned "clear" into "keep" (AsterYggdrasil#236 lost sixteen admin PATCH fields
/// that way).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NullablePatch<T> {
    /// Field was omitted from the request.
    #[default]
    Absent,
    /// Field was present with JSON `null`.
    Null,
    /// Field was present with a concrete value.
    Value(T),
}

impl<T> NullablePatch<T> {
    /// Returns whether the request supplied this field as either `null` or a concrete value.
    pub fn is_present(&self) -> bool {
        !matches!(self, Self::Absent)
    }

    /// The PATCH field as the two-level `Option` a repository update takes: `None` when the
    /// request omitted the field (keep), `Some(None)` when it supplied `null` (clear), and
    /// `Some(Some(value))` when it supplied a replacement.
    pub fn into_option(self) -> Option<Option<T>> {
        match self {
            Self::Absent => None,
            Self::Null => Some(None),
            Self::Value(value) => Some(Some(value)),
        }
    }
}

impl<T> From<Option<T>> for NullablePatch<T> {
    fn from(value: Option<T>) -> Self {
        match value {
            Some(value) => Self::Value(value),
            None => Self::Null,
        }
    }
}

impl<'de, T> Deserialize<'de> for NullablePatch<T>
where
    T: Deserialize<'de>,
{
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        Ok(match Option::<T>::deserialize(deserializer)? {
            Some(value) => Self::Value(value),
            None => Self::Null,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn patch_preserves_empty_values_and_rejects_wrong_types() {
        let dto: PatchDto = serde_json::from_value(json!({"title":"", "description":""})).unwrap();
        assert_eq!(dto.title, NullablePatch::Value(String::new()));
        assert_eq!(dto.description, NullablePatch::Value(String::new()));
        for value in [
            json!({"title":42}),
            json!({"description":[]}),
            json!({"title":false}),
        ] {
            assert!(serde_json::from_value::<PatchDto>(value).is_err());
        }
    }
    #[derive(Debug, Deserialize, PartialEq, Eq)]
    struct PatchDto {
        #[serde(default)]
        title: NullablePatch<String>,
        #[serde(default)]
        description: NullablePatch<String>,
    }

    #[test]
    fn into_option_maps_the_three_patch_states() {
        assert_eq!(NullablePatch::<u8>::Absent.into_option(), None);
        assert_eq!(NullablePatch::<u8>::Null.into_option(), Some(None));
        assert_eq!(NullablePatch::Value(7_u8).into_option(), Some(Some(7)));
    }

    #[test]
    fn nullable_patch_deserializes_absent_null_and_value_fields() {
        let dto: PatchDto = serde_json::from_value(json!({})).unwrap();
        assert_eq!(dto.title, NullablePatch::Absent);
        assert_eq!(dto.description, NullablePatch::Absent);
        assert!(!dto.title.is_present());

        let dto: PatchDto =
            serde_json::from_value(json!({ "title": null, "description": null })).unwrap();
        assert_eq!(dto.title, NullablePatch::Null);
        assert_eq!(dto.description, NullablePatch::Null);
        assert!(dto.title.is_present());

        let dto: PatchDto = serde_json::from_value(json!({
            "title": "new title",
            "description": "new description"
        }))
        .unwrap();
        assert_eq!(dto.title, NullablePatch::Value("new title".to_string()));
        assert_eq!(
            dto.description,
            NullablePatch::Value("new description".to_string())
        );
    }
}
