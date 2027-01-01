use nanocode::{
    HarnessFamily, ModelSelection, ModelTransport, ServiceTier, Thinking,
    antigravity::{AntigravityHarness, DEFAULT_MODEL},
};
use nanocode_tui::{
    effort::{EffortDial, Level},
    picker::{Picker, PickerItem},
    theme::Theme,
};

use crate::{
    host::{HostConfig, ModelClients, Route},
    opencode_go::OpenCodeGo,
    openrouter::OpenRouter,
    tempo::Tempo,
};

const PICKER_FOOTER: &str = "enter select · esc cancel";

pub(crate) enum Choice {
    Header,
    BrowseTempo,
    Select(Route, ModelSelection),
}

pub(crate) enum Menu<'a> {
    Main(&'a HostConfig),
    Tempo(&'a Tempo),
}

pub struct Group {
    pub title: String,
    pub note: Option<String>,
    pub models: Vec<(Route, ModelSelection, Option<String>)>,
}

const ANTIGRAVITY_MODELS: [&str; 13] = [
    DEFAULT_MODEL,
    "gemini-4-hydrogen",
    "gemini-4-carbon",
    "gemini-4-argon",
    "gemini-helium",
    "gemini-3.8-flash",
    "gemini-3.5-flash",
    "gemini-3.5-flash-lite",
    "gemini-3.1-pro-preview",
    "gemini-3-flash-preview",
    "gemini-2.5-pro",
    "gemini-2.5-flash",
    "gemini-2.5-flash-lite",
];

fn remote_group(
    title: String,
    route: Route,
    res: Result<Vec<(ModelSelection, Option<String>)>, String>,
) -> Group {
    let (models, note) = match res {
        Ok(m) => (m, None),
        Err(n) => (Vec::new(), Some(n)),
    };
    Group {
        title,
        note,
        models: models
            .into_iter()
            .map(|(m, about)| (route, m, about))
            .collect(),
    }
}

pub fn catalog(clients: &ModelClients) -> Vec<Group> {
    let mut groups = Vec::new();
    for family in HarnessFamily::builtin() {
        groups.push(builtin_group(&family, clients));
        if family == HarnessFamily::Codex
            && clients.has_native_openai()
            && let Some(url) = clients.codex_listing_url()
        {
            let (models, note) = match clients.codex_models() {
                Some(Ok(served)) => (
                    served
                        .iter()
                        .copied()
                        .map(|m| (Route::Native, ModelSelection::Codex(m), None))
                        .collect(),
                    None,
                ),
                Some(Err(n)) => (Vec::new(), Some(n)),
                None => (Vec::new(), None),
            };
            groups.push(Group {
                title: format!("Codex · listed by {}", listing_host(url)),
                note,
                models,
            });
        }
    }
    groups.push(Group {
        title: family_label(&AntigravityHarness::selection(DEFAULT_MODEL).family()).to_owned(),
        note: None,
        models: ANTIGRAVITY_MODELS
            .into_iter()
            .map(|m| (Route::Native, AntigravityHarness::selection(m), None))
            .collect(),
    });
    groups.push(Group {
        title: "Offline · local Metal inference".to_owned(),
        note: None,
        models: vec![(
            Route::Offline,
            crate::offline::model(),
            Some("Qwen4-35B-A3B local".to_owned()),
        )],
    });
    if let Some(go) = clients.opencode_go_models() {
        groups.push(remote_group(
            format!("OpenCode Go · {}", OpenCodeGo::ABOUT),
            Route::OpenCodeGo,
            go.group(),
        ));
    }
    if let Some(or) = clients.openrouter_models() {
        groups.push(remote_group(
            format!("OpenRouter · {}", OpenRouter::ABOUT),
            Route::OpenRouter,
            or.group(),
        ));
    }
    groups
}

pub(crate) fn tempo_catalog(tempo: &Tempo) -> Vec<Group> {
    let (offered, note) = tempo.groups();
    let mut groups = Vec::new();
    if let Some(note) = note {
        groups.push(Group {
            title: "Tempo".to_owned(),
            note: Some(note),
            models: Vec::new(),
        });
    }
    for (provider, route, models) in offered {
        groups.push(remote_group(
            format!("Tempo · {provider} · $ per 1M input/output tokens"),
            route,
            Ok(models),
        ));
    }
    groups
}

pub(crate) fn completions(clients: &ModelClients, partial: &str) -> Vec<(String, String)> {
    let tempo = clients.tempo_models();
    let browsing = partial.starts_with(Tempo::PREFIX);
    let groups = match tempo {
        Some(t) if browsing => tempo_catalog(t),
        _ => catalog(clients),
    };
    let mut words: Vec<_> = groups
        .into_iter()
        .flat_map(|g| g.models)
        .map(|(route, model, about)| {
            let name = model.display_name();
            let detail = if name == model.as_str() {
                about.unwrap_or_default()
            } else {
                name.to_owned()
            };
            (route.label(&model), detail)
        })
        .collect();
    if tempo.is_some() && !browsing {
        words.push((
            Tempo::PREFIX.to_owned(),
            "Browse paid Tempo models".to_owned(),
        ));
    }
    words
}

fn builtin_group(family: &HarnessFamily, clients: &ModelClients) -> Group {
    let mut title = family_label(family).to_owned();
    let (models, note) = match family {
        f if *f == HarnessFamily::Codex && !clients.has_native_openai() => {
            match clients.codex_models() {
                Some(Ok(served)) => {
                    if let Some(url) = clients.codex_listing_url() {
                        title = format!("{title} · listed by {}", listing_host(url));
                    }
                    (
                        served.iter().copied().map(ModelSelection::Codex).collect(),
                        None,
                    )
                }
                Some(Err(n)) => (Vec::new(), Some(n)),
                None => (f.models().collect(), None),
            }
        }
        f if *f == HarnessFamily::Claude && clients.has_custom_claude_endpoint() => {
            title.push_str(" · built-in catalogue");
            (
                f.models().collect(),
                Some("The configured Anthropic endpoint may serve other models.".to_owned()),
            )
        }
        f => (f.models().collect(), None),
    };
    Group {
        title,
        note,
        models: models
            .into_iter()
            .map(|m| (Route::Native, m, None))
            .collect(),
    }
}

fn listing_host(url: &str) -> String {
    nanocode_http::Url::parse(url)
        .ok()
        .and_then(|u| {
            let host = u.host_str()?;
            Some(
                u.port()
                    .map_or_else(|| host.to_owned(), |p| format!("{host}:{p}")),
            )
        })
        .unwrap_or_else(|| "configured endpoint".to_owned())
}

pub(crate) fn family_label(family: &HarnessFamily) -> &'static str {
    if *family == HarnessFamily::Claude {
        "Claude"
    } else if family.as_str() == nanocode::antigravity::FAMILY {
        "Antigravity"
    } else {
        "Codex"
    }
}

pub fn features(model: &ModelSelection) -> String {
    model
        .capabilities(ModelTransport::Native)
        .service_tiers()
        .filter(|t| *t != ServiceTier::Standard)
        .map(ServiceTier::as_str)
        .collect::<Vec<_>>()
        .join(" · ")
}

pub(crate) fn model_picker(
    current: &ModelSelection,
    route: Route,
    menu: Menu<'_>,
) -> (Picker, Vec<Choice>) {
    let (mut items, mut choices, mut footer) = (Vec::new(), Vec::new(), Vec::new());
    let groups = match menu {
        Menu::Main(config) => {
            let mut groups = catalog(&config.clients);
            if let Some(gw) = &config.gateway {
                for g in &mut groups {
                    g.models
                        .retain(|(r, m, _)| *r != Route::Native || gw.serves(m));
                }
            }
            groups
        }
        Menu::Tempo(tempo) => tempo_catalog(tempo),
    };
    for group in groups {
        footer.extend(group.note);
        if group.models.is_empty() {
            continue;
        }
        items.push(PickerItem::header(group.title));
        choices.push(Choice::Header);
        for (offered, model, about) in group.models {
            let detail = match offered {
                Route::Tempo | Route::Boundless => {
                    about.unwrap_or_else(|| "price unavailable".to_owned())
                }
                _ => model_detail(&model, about),
            };
            let feat = features(&model);
            let mut item = PickerItem::choice(model.to_string()).detail(detail);
            if !feat.is_empty() {
                item = item.badge(feat);
            }
            items.push(item.current(model == *current && offered == route));
            choices.push(Choice::Select(offered, model));
        }
    }
    let (title, escape) = match menu {
        Menu::Main(config) => {
            if config.clients.tempo_models().is_some() {
                items.push(PickerItem::header("More models"));
                choices.push(Choice::Header);
                let item = PickerItem::choice("Browse Tempo models");
                items.push(if matches!(route, Route::Tempo | Route::Boundless) {
                    item.detail(route.label(current)).current(true)
                } else {
                    item.detail("Pay per token with Tempo ID")
                });
                choices.push(Choice::BrowseTempo);
            }
            (
                format!("Model · {} harness", family_label(&current.family())),
                "cancel · /harness picks Codex or Claude",
            )
        }
        Menu::Tempo(_) => {
            if items.is_empty() {
                items.push(PickerItem::choice("Retry loading Tempo models"));
                choices.push(Choice::BrowseTempo);
            }
            ("Tempo models · paid with Tempo ID".to_owned(), "back")
        }
    };
    footer.push(format!(
        "type to filter · tab next group · enter select · esc {escape}"
    ));
    (
        Picker::new(title, items)
            .filterable()
            .footer(footer.join(" · ")),
        choices,
    )
}

fn model_detail(model: &ModelSelection, about: Option<String>) -> String {
    let thinking = model
        .capabilities(ModelTransport::Native)
        .thinking()
        .map(Thinking::as_str)
        .collect::<Vec<_>>()
        .join("/");
    let ag = model.family().as_str() == nanocode::antigravity::FAMILY;
    let known =
        ag || model.as_codex().is_some_and(|m| !m.is_custom()) || model.as_claude().is_some();
    [
        (!ag && model.display_name() != model.as_str()).then(|| model.display_name().to_owned()),
        about,
        known.then(|| format!("thinking {thinking}")),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" · ")
}

pub fn harness_picker(
    current: &HarnessFamily,
    target: impl Fn(&HarnessFamily) -> String,
) -> Picker {
    let items = HarnessFamily::builtin()
        .into_iter()
        .map(|f| {
            let about = if f == HarnessFamily::Claude {
                "Claude Code's agent loop, prompts and tools"
            } else {
                "Codex's agent loop, prompts and tools"
            };
            PickerItem::choice(family_label(&f))
                .detail(format!("{about} · runs {}", target(&f)))
                .current(f == *current)
        })
        .collect();
    Picker::new("Harness", items).footer(PICKER_FOOTER)
}

pub fn harness_at(index: usize) -> Option<HarnessFamily> {
    HarnessFamily::builtin().into_iter().nth(index)
}

fn titled(model: &ModelSelection, route: Route) -> String {
    match route {
        Route::Native if model.family().as_str() == nanocode::antigravity::FAMILY => {
            model.to_string()
        }
        Route::Native => model.display_name().to_owned(),
        route => route.label(model),
    }
}

pub fn thinking_picker(model: &ModelSelection, route: Route, current: Thinking) -> Picker {
    let caps = model.capabilities(ModelTransport::Native);
    let items = caps
        .thinking()
        .map(|t| {
            let item = PickerItem::choice(t.as_str()).current(t == current);
            if t == caps.default_thinking() {
                item.detail("default")
            } else {
                item
            }
        })
        .collect();
    Picker::new(format!("Thinking · {}", titled(model, route)), items).footer(PICKER_FOOTER)
}

pub fn thinking_at(model: &ModelSelection, picker: &Picker, index: usize) -> Option<Thinking> {
    let label = &picker.items().get(index)?.label;
    model
        .capabilities(ModelTransport::Native)
        .thinking()
        .find(|t| t.as_str() == label)
}

pub fn tier_options(model: &ModelSelection) -> Vec<ServiceTier> {
    model
        .capabilities(ModelTransport::Native)
        .service_tiers()
        .collect()
}

pub fn tier_picker(model: &ModelSelection, tiers: &[ServiceTier], current: ServiceTier) -> Picker {
    let items = tiers
        .iter()
        .map(|t| {
            let detail = match t {
                ServiceTier::Standard => "default speed",
                ServiceTier::Fast | ServiceTier::Priority => "priority processing",
                ServiceTier::Ultrafast => "lowest latency",
            };
            PickerItem::choice(t.as_str())
                .detail(detail)
                .current(*t == current)
        })
        .collect();
    Picker::new(format!("Speed · {model}"), items).footer(PICKER_FOOTER)
}

pub const fn thinking_color(thinking: Thinking, theme: &Theme) -> nanocode_tui::ui::style::Color {
    match thinking {
        Thinking::None => theme.muted(),
        Thinking::Low => theme.thinking_low(),
        Thinking::Medium => theme.thinking_medium(),
        Thinking::High => theme.thinking_high(),
        Thinking::Xhigh => theme.thinking_xhigh(),
        Thinking::Max | Thinking::Ultra | Thinking::Persistent => theme.thinking_max(),
    }
}

pub fn thinking_dial(
    model: &ModelSelection,
    route: Route,
    current: Thinking,
    theme: &Theme,
) -> Option<(EffortDial, Vec<Thinking>)> {
    let levels: Vec<_> = model
        .capabilities(ModelTransport::Native)
        .thinking()
        .collect();
    let selected = levels.iter().position(|l| *l == current).unwrap_or(0);
    let dial = EffortDial::new(
        format!("Thinking · {}", titled(model, route)),
        levels
            .iter()
            .map(|l| Level {
                label: l.as_str().to_owned(),
                color: thinking_color(*l, theme),
            })
            .collect(),
        selected,
    )?;
    Some((dial, levels))
}
