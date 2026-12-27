//! Reading the JSON other apps' APIs send.

use serde::de::DeserializeOwned;

/// Declares structs for the parts of an API's responses Coldarr reads. Every
/// field is optional, and null means the same as leaving it out.
macro_rules! api_structs {
    ($case:literal; $($(#[$meta:meta])* struct $name:ident {
        $($(#[$fmeta:meta])* $field:ident: $ty:ty),* $(,)?
    })*) => {
        $(
            $(#[$meta])*
            #[derive(Clone, Debug, Default, serde::Deserialize)]
            #[serde(default, rename_all = $case)]
            struct $name {
                $(
                    $(#[$fmeta])*
                    #[serde(deserialize_with = "crate::config::null_default")]
                    $field: $ty,
                )*
            }
        )*
    };
}
pub(crate) use api_structs;

/// Decodes a response. An empty one, or a bare null, holds nothing.
pub fn decode<T: DeserializeOwned + Default>(body: &[u8]) -> Result<T, serde_json::Error> {
    if body.is_empty() {
        return Ok(T::default());
    }
    serde_json::from_slice::<Option<T>>(body).map(Option::unwrap_or_default)
}

#[cfg(test)]
mod tests {
    use super::*;

    api_structs! { "camelCase";
        struct Sample {
            item_id: i64,
            names: Vec<String>,
        }
    }

    #[test]
    fn missing_and_null_are_defaults() {
        let sample: Sample = decode(br#"{"itemId": 3, "names": null, "extra": 1}"#).unwrap();
        assert_eq!((sample.item_id, sample.names.len()), (3, 0));
        assert_eq!(decode::<Sample>(b"null").unwrap().item_id, 0);
        assert_eq!(decode::<Sample>(b"").unwrap().item_id, 0);
        assert!(decode::<Sample>(b"{").is_err());
    }
}
