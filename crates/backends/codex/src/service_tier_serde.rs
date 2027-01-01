use std::fmt;

use crate::client::pricing::ServiceTier;
use serde::{
    Deserialize, Deserializer, Serializer,
    de::{Error, IgnoredAny, IntoDeserializer, MapAccess, Visitor},
    ser::SerializeMap,
};

pub(crate) fn serialize<S: Serializer>(tier: &ServiceTier, s: S) -> Result<S::Ok, S::Error> {
    let mut map = s.serialize_map(Some(1))?;
    map.serialize_entry("service_tier", tier)?;
    map.end()
}

pub(crate) fn serialize_admission<S: Serializer>(
    tier: &ServiceTier,
    s: S,
) -> Result<S::Ok, S::Error> {
    let mut map = s.serialize_map(Some(1))?;
    match tier {
        ServiceTier::Ultrafast => map.serialize_entry("service_tier", tier)?,
        _ => map.serialize_entry("fast_mode", &!matches!(tier, ServiceTier::Standard))?,
    }
    map.end()
}

pub(crate) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<ServiceTier, D::Error> {
    #[derive(Deserialize)]
    #[serde(field_identifier, rename_all = "snake_case")]
    enum Field {
        ServiceTier,
        FastMode,
        #[serde(other)]
        Ignore,
    }
    struct TierVisitor;
    impl<'de> Visitor<'de> for TierVisitor {
        type Value = ServiceTier;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("one service_tier or legacy fast_mode field")
        }
        fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
            let mut tier = None;
            while let Some(field) = map.next_key()? {
                let next = match field {
                    Field::ServiceTier => {
                        ServiceTier::deserialize(map.next_value::<String>()?.into_deserializer())?
                    }
                    Field::FastMode => ServiceTier::from_fast_mode(map.next_value::<bool>()?),
                    Field::Ignore => {
                        map.next_value::<IgnoredAny>()?;
                        continue;
                    }
                };
                if tier.replace(next).is_some() {
                    return Err(M::Error::custom(
                        "duplicate or conflicting service-tier fields",
                    ));
                }
            }
            tier.ok_or_else(|| M::Error::missing_field("service_tier"))
        }
    }
    d.deserialize_map(TierVisitor)
}
