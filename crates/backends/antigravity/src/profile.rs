use crate::sim::{Mutation, mutated};
use std::sync::Arc;

use nanocode_backend_antigravity_client::{
    BodyFacts, Content, ContentsBody, Json, Route, Trajectory,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Thinking {
    Level(&'static str),
    Budget(u32),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Profile {
    pub model: String,
    pub display: String,
    pub model_enum: &'static str,
    pub gemini: bool,
    pub max_output_tokens: u32,
    pub thinking: Thinking,
    pub context_window: u64,
    pub compaction_limit: u64,
    pub compaction_output_tokens: u32,
    pub max_user_requests: usize,
    pub claude_read_file: bool,
    pub skip_signature: bool,
}

pub const SKIP_SIGNATURE: &str = "c2tpcF90aG91Z2h0X3NpZ25hdHVyZV92YWxpZGF0b3I=";

impl Profile {
    pub fn for_model(model: &str) -> Self {
        let lower = model.to_ascii_lowercase();
        let base = Self {
            model: model.to_owned(),
            display: display_name(model),
            model_enum: "MODEL_PLACEHOLDER_M467",
            gemini: true,
            max_output_tokens: 65_536,
            thinking: Thinking::Level("HIGH"),
            context_window: 1_048_576,
            compaction_limit: 512_000,
            compaction_output_tokens: 32_768,
            max_user_requests: 10,
            claude_read_file: false,
            skip_signature: true,
        };
        if lower.starts_with("claude") {
            Self {
                display: model.to_owned(),
                model_enum: "MODEL_PLACEHOLDER_M359",
                gemini: false,
                max_output_tokens: 8_192,
                thinking: Thinking::Budget(4_096),
                context_window: 256_000,
                compaction_limit: 256_000,
                claude_read_file: true,
                skip_signature: false,
                ..base
            }
        } else if lower.starts_with("gemini-4-neon") {
            Self {
                display: "Gemini 4 Neon (High)".to_owned(),
                ..base
            }
        } else if lower.starts_with("gemini-3") {
            Self {
                compaction_limit: 256_000,
                ..base
            }
        } else if lower.starts_with("gemini-2") {
            Self {
                thinking: Thinking::Budget(4_096),
                compaction_limit: 256_000,
                ..base
            }
        } else {
            base
        }
    }

    pub fn with_level(mut self, level: Option<&'static str>) -> Self {
        let Some(level) = level else {
            return self;
        };
        match &self.thinking {
            Thinking::Level(_) => {
                self.thinking = Thinking::Level(level);
                if self.model.to_ascii_lowercase().starts_with("gemini-4-neon") {
                    let label = match level {
                        "LOW" | "MINIMAL" => "Low",
                        "MEDIUM" => "Medium",
                        "XHIGH" => "Extra High",
                        _ => "High",
                    };
                    self.display = format!("Gemini 4 Neon ({label})");
                }
            }
            Thinking::Budget(_) => {
                self.thinking = Thinking::Budget(match level {
                    "MINIMAL" => 0,
                    "LOW" => 1_024,
                    "MEDIUM" => 2_048,
                    "XHIGH" => 6_144,
                    _ => 4_096,
                });
            }
        }
        self
    }

    pub fn generation(&self, max_output_tokens: u32) -> Json {
        let thinking = match self.thinking {
            Thinking::Level(level) => Json::object([
                ("includeThoughts", Json::Bool(true)),
                ("thinkingLevel", Json::str(level)),
            ]),
            Thinking::Budget(budget) => Json::object([
                ("includeThoughts", Json::Bool(budget > 0)),
                ("thinkingBudget", Json::int(i64::from(budget))),
            ]),
        };
        Json::object([
            ("maxOutputTokens", Json::int(i64::from(max_output_tokens))),
            ("thinkingConfig", thinking),
        ])
    }
}

fn display_name(model: &str) -> String {
    model
        .split('-')
        .map(|word| {
            let mut chars = word.chars();
            chars.next().map_or_else(String::new, |first| {
                first.to_uppercase().chain(chars).collect()
            })
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub(crate) struct Ids {
    pub(crate) cascade: String,
    pub(crate) trajectory: String,
}

pub(crate) struct Prefix {
    pub(crate) system: Json,
    pub(crate) tools: Json,
}

impl Prefix {
    pub(crate) fn new(system: &str, declarations: &[String]) -> Self {
        Self {
            system: Json::object([
                ("role", Json::str("user")),
                (
                    "parts",
                    Json::Array(vec![Json::object([("text", Json::str(system))])]),
                ),
            ]),
            tools: Json::Array(
                declarations
                    .iter()
                    .map(|declaration| {
                        Json::object([(
                            "functionDeclarations",
                            Json::Array(vec![Json::Raw(declaration.clone())]),
                        )])
                    })
                    .collect(),
            ),
        }
    }
}

pub(crate) struct Request<'a> {
    pub(crate) contents: Arc<Vec<Content>>,
    pub(crate) extra: Option<&'a Content>,
    pub(crate) prefix: &'a Prefix,
    pub(crate) profile: &'a Profile,
    pub(crate) ids: &'a Ids,
    pub(crate) step: u64,
    pub(crate) call: u64,
    pub(crate) max_output_tokens: u32,
    pub(crate) execution: Option<&'a str>,
    pub(crate) labels: LabelsMode,
    pub(crate) fast_mode: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LabelsMode {
    None,
    Full,
    VertexConversation,
}

impl LabelsMode {
    pub(crate) const fn for_route(route: &Route) -> Self {
        match route {
            Route::Vertex { .. } => Self::VertexConversation,
            Route::VertexExpress => Self::None,
            Route::Gateway | Route::GeminiApi | Route::Antigravity { .. } | Route::GoogleAiPlan => {
                Self::Full
            }
        }
    }
}

impl Request<'_> {
    pub(crate) fn body(&self) -> ContentsBody {
        ContentsBody::new(Arc::clone(&self.contents), self.extra.cloned(), self.tail())
    }

    pub(crate) fn facts(&self) -> BodyFacts {
        BodyFacts {
            thinking_level: matches!(self.profile.thinking, Thinking::Level(_)),
            trajectory: Some(Trajectory {
                cascade: self.ids.cascade.clone(),
                id: self.ids.trajectory.clone(),
                step: self.step,
            }),
        }
    }

    fn tail(&self) -> String {
        let mut out = String::from("], \"systemInstruction\":");
        self.prefix.system.write(&mut out);
        out.push_str(", \"tools\":");
        self.prefix.tools.write(&mut out);
        if let Some(labels) = self.labels() {
            out.push_str(", \"labels\":");
            labels.write(&mut out);
        }
        if self.fast_mode && !mutated(Mutation::PriorityOmitted) {
            out.push_str(r#", "serviceTier":"priority""#);
        }
        out.push_str(", \"generationConfig\":");
        self.profile
            .generation(self.max_output_tokens)
            .write(&mut out);
        out.push('}');
        out
    }

    fn labels(&self) -> Option<Json> {
        let flag = |value: bool| Json::str(if value { "true" } else { "false" });
        match self.labels {
            LabelsMode::None => None,
            LabelsMode::VertexConversation => {
                if mutated(Mutation::VertexConversationLabelOmitted) || self.ids.cascade.is_empty()
                {
                    return None;
                }
                let sanitized: String = self
                    .ids
                    .cascade
                    .chars()
                    .map(|ch| {
                        let lower = ch.to_ascii_lowercase();
                        if lower.is_ascii_lowercase()
                            || lower.is_ascii_digit()
                            || lower == '-'
                            || lower == '_'
                        {
                            lower
                        } else {
                            '-'
                        }
                    })
                    .take(63)
                    .collect();
                (!sanitized.is_empty())
                    .then(|| Json::object([("conversation_id", Json::str(sanitized))]))
            }
            LabelsMode::Full => {
                let mut pairs = vec![
                    ("cascade_id", Json::str(self.ids.cascade.clone())),
                    ("client", Json::str("antigravity-cli")),
                    (
                        "goog-originating-logical-product-id",
                        Json::str("48c6cd67-05ce-4112-a170-ad8e0c7c136c"),
                    ),
                    ("goog-originating-service-id", Json::str("a153-a454-6272")),
                ];
                if let Some(execution) = self.execution {
                    pairs.push(("last_execution_id", Json::str(execution)));
                }
                pairs.extend([
                    ("last_step_index", Json::str(self.step.to_string())),
                    ("model_enum", Json::str(self.profile.model_enum)),
                    (
                        "request_id",
                        Json::str(format!("{}-{}", self.ids.trajectory, self.call)),
                    ),
                    ("root_cascade_id", Json::str(self.ids.cascade.clone())),
                    ("trajectory_id", Json::str(self.ids.trajectory.clone())),
                ]);
                if !mutated(Mutation::GatewayTrajectorySourceOmitted) {
                    pairs.push((
                        "trajectory_source",
                        Json::str("CORTEX_TRAJECTORY_SOURCE_CLI"),
                    ));
                }
                pairs.extend([
                    ("used_claude", flag(false)),
                    ("used_claude_conservative", flag(false)),
                    ("used_non_gemini_model", flag(!self.profile.gemini)),
                ]);
                Some(Json::object(pairs))
            }
        }
    }
}
