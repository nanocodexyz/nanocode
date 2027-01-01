use serde::{Deserialize, Serialize, de::DeserializeOwned};

#[must_use]
pub fn valid_image_file_id(file_id: &str) -> bool {
    !file_id.is_empty()
        && file_id.len() <= 512
        && file_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

#[doc(hidden)]
pub fn serialize_file_id<S: serde::Serializer>(
    file_id: &str,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    if !valid_image_file_id(file_id) {
        return Err(serde::ser::Error::custom("invalid image file_id"));
    }
    serializer.serialize_str(file_id)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum ImageReference {
    Inline {
        image_url: String,
    },
    File {
        #[serde(serialize_with = "serialize_file_id")]
        file_id: String,
    },
}

impl<'de> Deserialize<'de> for ImageReference {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Inline {
            image_url: String,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct File {
            file_id: String,
        }
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Wire {
            Inline(Inline),
            File(File),
        }
        match Wire::deserialize(deserializer)? {
            Wire::Inline(Inline { image_url }) => Ok(Self::Inline { image_url }),
            Wire::File(File { file_id }) if valid_image_file_id(&file_id) => {
                Ok(Self::File { file_id })
            }
            Wire::File(_) => Err(serde::de::Error::custom("invalid image file_id")),
        }
    }
}

pub(crate) fn decode_image<D: DeserializeOwned>(
    value: serde_json::Value,
    strip_encoded_bytes: bool,
) -> Result<(ImageReference, D), String> {
    let serde_json::Value::Object(mut object) = value else {
        return Err("expected image object".to_owned());
    };
    object.remove("type");
    let detail = object.remove("detail");
    if strip_encoded_bytes
        && object.contains_key("image_url")
        && object
            .get("encoded_bytes")
            .is_some_and(serde_json::Value::is_u64)
    {
        object.remove("encoded_bytes");
    }
    let reference = serde_json::from_value(serde_json::Value::Object(object))
        .map_err(|error| error.to_string())?;
    let detail = serde_json::from_value(detail.unwrap_or(serde_json::Value::Null))
        .map_err(|error| error.to_string())?;
    Ok((reference, detail))
}
