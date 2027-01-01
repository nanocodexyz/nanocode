use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

const NANO_USD_PER_USD: u64 = 1_000_000_000;

#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
pub struct UsdAmount {
    nano_usd: u64,
}

impl UsdAmount {
    #[must_use]
    pub const fn from_nano_usd(nano_usd: u64) -> Self {
        Self { nano_usd }
    }

    #[must_use]
    pub const fn nano_usd(self) -> u64 {
        self.nano_usd
    }

    #[must_use]
    pub fn decimal(self) -> String {
        let (whole, fractional) = (
            self.nano_usd / NANO_USD_PER_USD,
            self.nano_usd % NANO_USD_PER_USD,
        );
        if fractional == 0 {
            return whole.to_string();
        }
        format!(
            "{whole}.{}",
            format!("{fractional:09}").trim_end_matches('0')
        )
    }

    #[must_use]
    #[allow(clippy::cast_precision_loss)]
    pub fn as_f64(self) -> f64 {
        self.nano_usd as f64 / NANO_USD_PER_USD as f64
    }

    #[must_use]
    pub const fn saturating_add(self, other: Self) -> Self {
        Self {
            nano_usd: self.nano_usd.saturating_add(other.nano_usd),
        }
    }

    #[must_use]
    pub const fn saturating_mul(tokens: u64, nano_usd_per_token: u64) -> Self {
        Self {
            nano_usd: tokens.saturating_mul(nano_usd_per_token),
        }
    }
}

pub mod usd_number {
    use super::UsdAmount;
    use serde::{Deserialize, Deserializer, Serializer, de};

    #[allow(clippy::ref_option)]
    pub fn serialize<S: Serializer>(
        value: &Option<UsdAmount>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match value {
            Some(amount) => serializer.serialize_f64(amount.as_f64()),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<UsdAmount>, D::Error> {
        Option::<f64>::deserialize(deserializer)?
            .map(|usd| {
                if !usd.is_finite() || usd < 0.0 {
                    return Err(de::Error::custom("cost must be a non-negative USD amount"));
                }
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                Ok(UsdAmount::from_nano_usd((usd * 1e9).round() as u64))
            })
            .transpose()
    }
}

pub mod reported_usd_number {
    use std::fmt;

    use super::{NANO_USD_PER_USD, UsdAmount};
    use serde::{
        Deserializer,
        de::{self, IgnoredAny, MapAccess, Unexpected, Visitor},
    };

    pub use super::usd_number::serialize;

    fn from_non_negative_f64(usd: f64) -> Option<UsdAmount> {
        if !usd.is_finite() || usd < 0.0 {
            return None;
        }
        let scaled = (usd * 1e9).round();
        #[allow(clippy::cast_precision_loss)]
        if !scaled.is_finite() || scaled < 0.0 || scaled >= u64::MAX as f64 {
            return None;
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        Some(UsdAmount::from_nano_usd(scaled as u64))
    }

    struct ReportedUsdVisitor;

    impl<'de> Visitor<'de> for ReportedUsdVisitor {
        type Value = Option<UsdAmount>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a USD number, null, or an empty object")
        }

        fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_some<D: Deserializer<'de>>(
            self,
            deserializer: D,
        ) -> Result<Self::Value, D::Error> {
            deserializer.deserialize_any(self)
        }

        fn visit_u64<E: de::Error>(self, value: u64) -> Result<Self::Value, E> {
            Ok(value
                .checked_mul(NANO_USD_PER_USD)
                .map(UsdAmount::from_nano_usd))
        }

        fn visit_i64<E: de::Error>(self, value: i64) -> Result<Self::Value, E> {
            Ok(u64::try_from(value)
                .ok()
                .and_then(|v| v.checked_mul(NANO_USD_PER_USD))
                .map(UsdAmount::from_nano_usd))
        }

        fn visit_f64<E: de::Error>(self, value: f64) -> Result<Self::Value, E> {
            Ok(from_non_negative_f64(value))
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            if !crate::sim::mutated(crate::sim::Mutation::ReportedUsdRejectsEmptyObject)
                && map.next_entry::<IgnoredAny, IgnoredAny>()?.is_none()
            {
                Ok(None)
            } else {
                Err(de::Error::invalid_type(Unexpected::Map, &self))
            }
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<UsdAmount>, D::Error> {
        deserializer.deserialize_any(ReportedUsdVisitor)
    }
}

impl fmt::Display for UsdAmount {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "${}", self.decimal())
    }
}

impl Serialize for UsdAmount {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.decimal())
    }
}

impl<'de> Deserialize<'de> for UsdAmount {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        parse_decimal_usd(&String::deserialize(deserializer)?)
            .map(Self::from_nano_usd)
            .map_err(de::Error::custom)
    }
}

fn parse_decimal_usd(value: &str) -> Result<u64, &'static str> {
    if value.is_empty() {
        return Err("USD amount must not be empty");
    }
    let (whole, fractional) = value.split_once('.').unwrap_or((value, ""));
    if whole.is_empty()
        || !whole.bytes().all(|b| b.is_ascii_digit())
        || !fractional.bytes().all(|b| b.is_ascii_digit())
    {
        return Err("expected a non-negative decimal USD amount");
    }
    if fractional.len() > 9 {
        return Err("USD amount has more than nine decimal places");
    }
    let too_large = "USD amount is too large";
    let whole = whole.parse::<u64>().map_err(|_| too_large)?;
    let fractional = if fractional.is_empty() {
        0
    } else {
        let scale = 10_u64.pow(9 - fractional.len() as u32);
        fractional
            .parse::<u64>()
            .map_err(|_| too_large)?
            .checked_mul(scale)
            .ok_or(too_large)?
    };
    whole
        .checked_mul(NANO_USD_PER_USD)
        .and_then(|w| w.checked_add(fractional))
        .ok_or(too_large)
}
