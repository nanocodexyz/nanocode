use serde::{Deserialize, Serialize};

use super::UsdAmount;
use crate::{Model, responses::Usage};

const LONG_CONTEXT_THRESHOLD: u64 = 272_000;

#[derive(Clone, Copy)]
struct TokenRates {
    input: u64,
    cached_input: u64,
    cache_write_input: u64,
    output: u64,
}

impl TokenRates {
    const fn new(input: u64, cached_input: u64, cache_write_input: u64, output: u64) -> Self {
        Self {
            input,
            cached_input,
            cache_write_input,
            output,
        }
    }

    const fn scale(self, factor: u64) -> Self {
        Self::new(
            self.input * factor,
            self.cached_input * factor,
            self.cache_write_input * factor,
            self.output * factor,
        )
    }

    const fn long_context(self) -> Self {
        Self::new(
            self.input * 2,
            self.cached_input * 2,
            self.cache_write_input * 2,
            self.output * 3 / 2,
        )
    }

    const fn for_model(model: Model, service_tier: ServiceTier, input_tokens: u64) -> Option<Self> {
        use ServiceTier::{Fast, Priority, Standard, Ultrafast};

        let base = match model {
            Model::Glm53 => return Some(Self::new(1_400, 260, 1_400, 4_400)),
            Model::Kimi => return Some(Self::new(3_000, 300, 3_000, 15_000)),
            Model::Mimo => return Some(Self::new(435, 4, 435, 870)),
            Model::Custom(_) | Model::DaybreakBlue | Model::DaybreakRed => return None,
            Model::Sol62 | Model::Sol => Self::new(2_000, 100, 2_500, 10_000),
            Model::Terra => Self::new(1_000, 50, 1_250, 5_000),
            Model::Luna => Self::new(100, 10, 125, 500),
            Model::Astra63 | Model::Astra62 => Self::new(8_000, 400, 10_000, 40_000),
            Model::Astra => Self::new(10_000, 1_000, 12_500, 50_000),
        };
        let mult = match (model, service_tier) {
            (_, Standard) => 1,
            (Model::Sol62 | Model::Astra62, Ultrafast) => 3,
            (Model::Sol | Model::Astra, Ultrafast) => 6,
            (_, Priority | Fast | Ultrafast) => 2,
        };
        let rates = base.scale(mult);
        Some(if input_tokens > LONG_CONTEXT_THRESHOLD {
            rates.long_context()
        } else {
            rates
        })
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceTier {
    #[default]
    Standard,
    Priority,
    Fast,
    Ultrafast,
}

impl ServiceTier {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Priority => "priority",
            Self::Fast => "fast",
            Self::Ultrafast => "ultrafast",
        }
    }

    #[must_use]
    pub const fn from_fast_mode(enabled: bool) -> Self {
        if enabled { Self::Fast } else { Self::Standard }
    }

    #[must_use]
    pub const fn effective_for_model(self, model: Model) -> Self {
        match (model, self) {
            (Model::Glm53 | Model::Kimi | Model::Mimo, _) => Self::Standard,
            (Model::Terra | Model::Luna | Model::Astra63, Self::Ultrafast) => Self::Fast,
            _ => self,
        }
    }

    #[must_use]
    pub fn from_reported(value: &str) -> Option<Self> {
        match value.to_ascii_lowercase().as_str() {
            "standard" | "default" => Some(Self::Standard),
            "priority" => Some(Self::Priority),
            "fast" => Some(Self::Fast),
            "ultrafast" => Some(Self::Ultrafast),
            _ => None,
        }
    }

    #[must_use]
    pub const fn served(self, reported: Option<Self>) -> Self {
        match (self, reported) {
            (_, Some(Self::Standard)) => Self::Standard,
            (Self::Standard, Some(tier)) => tier,
            _ => self,
        }
    }

    #[must_use]
    pub const fn for_model(model: Model, fast_mode: bool) -> Self {
        Self::from_fast_mode(fast_mode).effective_for_model(model)
    }

    #[doc(hidden)]
    pub const fn request_value(self, model: Model) -> Option<&'static str> {
        match self.effective_for_model(model) {
            Self::Standard => None,
            Self::Priority | Self::Fast => Some("priority"),
            Self::Ultrafast => Some("ultrafast"),
        }
    }
}

impl From<bool> for ServiceTier {
    fn from(enabled: bool) -> Self {
        Self::from_fast_mode(enabled)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct EstimatedUsdCost {
    #[serde(rename = "usd")]
    amount: UsdAmount,
    #[serde(rename = "input_usd")]
    input: UsdAmount,
    #[serde(rename = "cached_input_usd")]
    cached_input: UsdAmount,
    #[serde(rename = "cache_write_input_usd")]
    cache_write_input: UsdAmount,
    #[serde(rename = "output_usd")]
    output: UsdAmount,
    #[serde(default)]
    service_tier: ServiceTier,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct ReportedCost {
    pub usd: UsdAmount,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_usd: Option<UsdAmount>,
}

impl ReportedCost {
    #[must_use]
    pub fn as_cost(self, service_tier: ServiceTier) -> EstimatedUsdCost {
        let input = self.input_usd.unwrap_or_default().min(self.usd);
        EstimatedUsdCost {
            amount: self.usd,
            input,
            cached_input: UsdAmount::default(),
            cache_write_input: UsdAmount::default(),
            output: UsdAmount::from_nano_usd(self.usd.nano_usd() - input.nano_usd()),
            service_tier,
        }
    }
}

impl EstimatedUsdCost {
    #[must_use]
    pub const fn new(
        input: UsdAmount,
        cached_input: UsdAmount,
        cache_write_input: UsdAmount,
        output: UsdAmount,
        service_tier: ServiceTier,
    ) -> Self {
        Self {
            amount: input
                .saturating_add(cached_input)
                .saturating_add(cache_write_input)
                .saturating_add(output),
            input,
            cached_input,
            cache_write_input,
            output,
            service_tier,
        }
    }

    #[must_use]
    pub const fn amount(&self) -> UsdAmount {
        self.amount
    }

    #[must_use]
    pub const fn input(&self) -> UsdAmount {
        self.input
    }

    #[must_use]
    pub const fn cached_input(&self) -> UsdAmount {
        self.cached_input
    }

    #[must_use]
    pub const fn cache_write_input(&self) -> UsdAmount {
        self.cache_write_input
    }

    #[must_use]
    pub const fn output(&self) -> UsdAmount {
        self.output
    }

    #[must_use]
    pub const fn service_tier(&self) -> ServiceTier {
        self.service_tier
    }

    #[must_use]
    pub fn saturating_add(self, other: Self) -> Self {
        debug_assert_eq!(self.service_tier, other.service_tier);
        Self {
            amount: self.amount.saturating_add(other.amount),
            input: self.input.saturating_add(other.input),
            cached_input: self.cached_input.saturating_add(other.cached_input),
            cache_write_input: self
                .cache_write_input
                .saturating_add(other.cache_write_input),
            output: self.output.saturating_add(other.output),
            service_tier: self.service_tier,
        }
    }
}

#[must_use]
pub fn estimate(usage: &Usage, service_tier: ServiceTier) -> EstimatedUsdCost {
    estimate_for_model(usage, Model::Sol, service_tier)
}

#[must_use]
pub fn estimate_for_model(
    usage: &Usage,
    model: Model,
    service_tier: ServiceTier,
) -> EstimatedUsdCost {
    try_estimate_for_model(usage, model, service_tier)
        .unwrap_or_else(|| zero_cost(service_tier.effective_for_model(model)))
}

#[must_use]
pub fn try_estimate_for_model(
    usage: &Usage,
    model: Model,
    service_tier: ServiceTier,
) -> Option<EstimatedUsdCost> {
    let service_tier = service_tier.effective_for_model(model);
    if let Some(reported) = usage.provider_cost() {
        return Some(reported.as_cost(service_tier));
    }
    let rates = TokenRates::for_model(model, service_tier, usage.input_tokens)?;
    let (cached, cache_write) = usage
        .input_tokens_details
        .as_ref()
        .map_or((0, 0), |d| (d.cached_tokens, d.cache_write_tokens));
    Some(estimate_with_rates(
        usage.input_tokens,
        cached,
        cache_write,
        usage.output_tokens,
        rates,
        service_tier,
    ))
}

#[must_use]
pub const fn estimate_tokens(
    input_tokens: u64,
    cached_input_tokens: u64,
    cache_write_input_tokens: u64,
    output_tokens: u64,
    model: Model,
    service_tier: ServiceTier,
) -> EstimatedUsdCost {
    let service_tier = service_tier.effective_for_model(model);
    let Some(rates) = TokenRates::for_model(model, service_tier, input_tokens) else {
        return zero_cost(service_tier);
    };
    estimate_with_rates(
        input_tokens,
        cached_input_tokens,
        cache_write_input_tokens,
        output_tokens,
        rates,
        service_tier,
    )
}

const fn zero_cost(service_tier: ServiceTier) -> EstimatedUsdCost {
    let zero = UsdAmount::from_nano_usd(0);
    EstimatedUsdCost::new(zero, zero, zero, zero, service_tier)
}

const fn min_u64(a: u64, b: u64) -> u64 {
    if a < b { a } else { b }
}

const fn estimate_with_rates(
    input_tokens: u64,
    cached_input_tokens: u64,
    cache_write_input_tokens: u64,
    output_tokens: u64,
    rates: TokenRates,
    service_tier: ServiceTier,
) -> EstimatedUsdCost {
    let cached = min_u64(cached_input_tokens, input_tokens);
    let remaining = input_tokens.saturating_sub(cached);
    let cache_write = min_u64(cache_write_input_tokens, remaining);
    let ordinary = remaining.saturating_sub(cache_write);
    EstimatedUsdCost::new(
        UsdAmount::saturating_mul(ordinary, rates.input),
        UsdAmount::saturating_mul(cached, rates.cached_input),
        UsdAmount::saturating_mul(cache_write, rates.cache_write_input),
        UsdAmount::saturating_mul(output_tokens, rates.output),
        service_tier,
    )
}
