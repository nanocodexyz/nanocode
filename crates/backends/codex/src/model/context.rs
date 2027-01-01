use std::{fmt::Write as _, sync::Arc};

use super::input::{
    MULTI_AGENT_MODES, PERSISTENT_MODE_CLOSE, PERSISTENT_MODE_OPEN, is_persistent_message,
    visible_persistent_mode,
};
use crate::agent::ExecutionEnvironment;
use crate::client::{
    __private::{ManagedSessionState, ModelConfig},
    Model,
    responses::{ContentItem, MessageRole, ResponseItem},
};
pub(crate) use crate::session::{
    AgentsMdSnapshot, ContextBaseline, ContextSnapshot, EnvironmentSnapshot,
};

const REPLACEMENT_NOTICE: &str =
    "These AGENTS.md instructions replace all previously provided AGENTS.md instructions.";
const REMOVAL_NOTICE: &str = "The previously provided AGENTS.md instructions no longer apply.";
pub(super) const HOST_INSTRUCTIONS_ID_PREFIX: &str = "msg_host_";

pub(super) fn permissions_instructions() -> String {
    let sandbox =
        include_str!("prompts/danger_full_access.md").replace("{{ network_access }}", "enabled");
    format!(
        "<permissions instructions>\n{sandbox}{}</permissions instructions>",
        include_str!("prompts/never.md"),
    )
}

pub(in crate::model) fn dev_input_text(item: &ResponseItem) -> Option<&str> {
    match item {
        ResponseItem::Message {
            role: MessageRole::Developer,
            content,
            ..
        } => match content.as_slice() {
            [ContentItem::InputText { text }] => Some(text.as_ref()),
            _ => None,
        },
        _ => None,
    }
}

impl ContextBaseline {
    pub(crate) fn reconstruct(history: &[ResponseItem]) -> Self {
        Self::reconstruct_iter(history.iter())
    }

    pub(crate) fn reconstruct_iter<'a>(
        history: impl IntoIterator<Item = &'a ResponseItem>,
    ) -> Self {
        let s = ContextSnapshot::reconstruct_iter(history);
        if s.is_empty() {
            Self::Missing
        } else {
            Self::Known(s)
        }
    }
}

#[derive(Clone)]
pub(crate) struct ContextState {
    selected_agents_md: Option<Arc<str>>,
    visible: Option<ContextSnapshot>,
    host_instructions: Option<String>,
    persistent_mode: Option<String>,
}

pub(crate) struct ContextUpdate {
    pub(crate) item: ResponseItem,
    pub(crate) full: bool,
}

impl ContextState {
    pub(crate) fn new(selected_agents_md: Option<Arc<str>>, baseline: ContextBaseline) -> Self {
        Self {
            selected_agents_md,
            visible: match baseline {
                ContextBaseline::Missing => None,
                ContextBaseline::Known(s) => Some(s),
            },
            host_instructions: None,
            persistent_mode: None,
        }
    }

    pub(crate) fn capture(
        &self,
        cwd: &str,
        shell: &str,
        execution_environment: Option<&ExecutionEnvironment>,
    ) -> ContextSnapshot {
        ContextSnapshot::capture(
            cwd,
            shell,
            self.selected_agents_md.as_deref(),
            execution_environment,
        )
    }

    pub(crate) fn update(&mut self, current: ContextSnapshot) -> Option<ContextUpdate> {
        let full = self.visible.is_none();
        let item = self
            .visible
            .as_ref()
            .map_or_else(|| Some(current.full_item()), |p| current.diff_item(p));
        self.visible = Some(current);
        item.map(|item| ContextUpdate { item, full })
    }

    pub(crate) fn establish(&mut self, current: ContextSnapshot) {
        self.visible = Some(current);
    }

    pub(crate) fn require_full_reinjection(&mut self) {
        self.visible = None;
        self.host_instructions = None;
    }

    pub(crate) fn observe_persistent_mode(&mut self, current: Option<String>) -> Option<String> {
        std::mem::replace(&mut self.persistent_mode, current)
    }

    pub(crate) fn observe_host_instructions(&mut self, current: &str) -> bool {
        if self.host_instructions.as_deref() == Some(current) {
            return false;
        }
        self.host_instructions = Some(current.to_owned());
        true
    }

    pub(crate) fn restore_host_instructions(
        &mut self,
        managed: &ManagedSessionState,
        config: &ModelConfig,
    ) {
        let latest = managed
            .history()
            .filter_map(|item| {
                let ResponseItem::Message {
                    id,
                    role: MessageRole::Developer,
                    content,
                    status: None,
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                } = item
                else {
                    return None;
                };
                let [ContentItem::InputText { text }] = content.as_slice() else {
                    return None;
                };
                let id = id.as_ref();
                if id.is_some_and(|i| managed.client_authored().contains(i.as_str()))
                    || is_persistent_message(text)
                {
                    return None;
                }
                Some((text.as_ref(), id))
            })
            .last();
        self.persistent_mode = managed
            .history()
            .filter_map(dev_input_text)
            .filter_map(visible_persistent_mode)
            .last()
            .flatten();
        let current = config.host_instructions();
        let legacy = config.codesign && !matches!(config.model, Model::Custom(_));
        let visible = latest.is_some_and(|(text, id)| {
            if id.is_some_and(|i| i.starts_with(HOST_INSTRUCTIONS_ID_PREFIX)) {
                text == current
            } else {
                (legacy && text == current)
                    || canonical_host_instructions(text) == Some(current.trim_end())
            }
        });
        self.host_instructions = visible.then_some(current);
    }

    pub(crate) const fn snapshot(&self) -> Option<&ContextSnapshot> {
        self.visible.as_ref()
    }

    pub(crate) fn baseline(&self) -> ContextBaseline {
        self.visible.as_ref().map_or(ContextBaseline::Missing, |s| {
            ContextBaseline::Known(s.clone())
        })
    }
}

fn canonical_host_instructions(text: &str) -> Option<&str> {
    let tail = text.strip_prefix(&permissions_instructions())?;
    let tail = tail
        .strip_suffix(PERSISTENT_MODE_CLOSE)
        .and_then(|t| t.rsplit_once(PERSISTENT_MODE_OPEN))
        .and_then(|(t, _)| t.strip_suffix("\n\n"))
        .unwrap_or(tail);
    let tail = MULTI_AGENT_MODES
        .iter()
        .find_map(|m| tail.strip_suffix(m)?.strip_suffix("\n\n"))
        .unwrap_or(tail);
    if tail.is_empty() {
        Some(tail)
    } else {
        tail.strip_prefix("\n\n")
    }
}

impl ContextSnapshot {
    pub(crate) fn capture(
        cwd: &str,
        shell: &str,
        agents_md: Option<&str>,
        execution_environment: Option<&ExecutionEnvironment>,
    ) -> Self {
        let detected;
        let env = match execution_environment {
            Some(configured) => configured,
            None => {
                detected = detected_execution_environment();
                &detected
            }
        };
        Self::capture_at(
            env.working_directory.as_deref().unwrap_or(cwd),
            env.shell.as_deref().unwrap_or(shell),
            agents_md,
            &env.current_date(),
            &env.timezone,
        )
    }

    pub(super) fn capture_at(
        cwd: &str,
        shell: &str,
        agents_md: Option<&str>,
        current_date: &str,
        timezone: &str,
    ) -> Self {
        Self {
            agents_md: agents_md.map(|text| AgentsMdSnapshot {
                directory: cwd.to_owned(),
                text: text.to_owned(),
            }),
            environment: Some(EnvironmentSnapshot {
                cwd: cwd.to_owned(),
                shell: shell.to_owned(),
                current_date: current_date.to_owned(),
                timezone: timezone.to_owned(),
            }),
        }
    }

    pub(crate) fn reconstruct_iter<'a>(
        history: impl IntoIterator<Item = &'a ResponseItem>,
    ) -> Self {
        let (mut agents_md, mut environment) = (None, None);
        let texts = history
            .into_iter()
            .flat_map(|item| match item {
                ResponseItem::Message {
                    role: MessageRole::User,
                    content,
                    ..
                } => content.as_slice(),
                _ => &[],
            })
            .filter_map(|c| match c {
                ContentItem::InputText { text } => Some(text.as_ref()),
                _ => None,
            });
        for text in texts {
            if text.starts_with("# AGENTS.md instructions") {
                agents_md = parse_agents_md(text);
            }
            if text.starts_with("<environment_context>") {
                apply_environment_fragment(&mut environment, text);
            }
        }
        Self {
            agents_md,
            environment,
        }
    }

    pub(crate) const fn is_empty(&self) -> bool {
        self.agents_md.is_none() && self.environment.is_none()
    }

    pub(crate) fn full_item(&self) -> ResponseItem {
        let mut content = Vec::with_capacity(2);
        if let Some(a) = &self.agents_md {
            content.push(ContentItem::input_text(render_agents_md(a, &a.text)));
        }
        if let Some(e) = &self.environment
            && let Some(rendered) = render_environment(e, None)
        {
            content.push(ContentItem::input_text(rendered));
        }
        ResponseItem::message(MessageRole::User, content)
    }

    fn diff_item(&self, previous: &Self) -> Option<ResponseItem> {
        let mut content = Vec::with_capacity(2);
        let agents = match (&previous.agents_md, &self.agents_md) {
            (a, b) if a == b => None,
            (Some(_), Some(a)) => Some(render_agents_md(
                a,
                &format!("{REPLACEMENT_NOTICE}\n\n{}", a.text),
            )),
            (Some(_), None) => Some(format!(
                "# AGENTS.md instructions\n\n<INSTRUCTIONS>\n{REMOVAL_NOTICE}\n</INSTRUCTIONS>"
            )),
            (None, Some(a)) => Some(render_agents_md(a, &a.text)),
            (None, None) => None,
        };
        if let Some(text) = agents {
            content.push(ContentItem::input_text(text));
        }
        if let Some(after) = &self.environment
            && previous.environment.as_ref() != Some(after)
            && let Some(rendered) = render_environment(after, previous.environment.as_ref())
        {
            content.push(ContentItem::input_text(rendered));
        }
        (!content.is_empty()).then(|| ResponseItem::message(MessageRole::User, content))
    }
}

fn parse_agents_md(text: &str) -> Option<AgentsMdSnapshot> {
    if text.contains(REMOVAL_NOTICE) {
        return None;
    }
    let body = between(text, "<INSTRUCTIONS>\n", "\n</INSTRUCTIONS>")?;
    let body = body
        .strip_prefix(REPLACEMENT_NOTICE)
        .and_then(|s| s.strip_prefix("\n\n"))
        .unwrap_or(body);
    let directory = text
        .lines()
        .next()
        .and_then(|l| l.strip_prefix("# AGENTS.md instructions for "))
        .unwrap_or_default()
        .to_owned();
    Some(AgentsMdSnapshot {
        directory,
        text: body.to_owned(),
    })
}

fn apply_environment_fragment(current: &mut Option<EnvironmentSnapshot>, fragment: &str) {
    let env = current.get_or_insert_with(|| EnvironmentSnapshot {
        cwd: String::new(),
        shell: String::new(),
        current_date: String::new(),
        timezone: String::new(),
    });
    for (field, tag) in [
        (&mut env.cwd, "cwd"),
        (&mut env.shell, "shell"),
        (&mut env.current_date, "current_date"),
        (&mut env.timezone, "timezone"),
    ] {
        if let Some(val) = between(fragment, &format!("<{tag}>"), &format!("</{tag}>")) {
            *field = val
                .replace("&lt;", "<")
                .replace("&gt;", ">")
                .replace("&quot;", "\"")
                .replace("&apos;", "'")
                .replace("&amp;", "&");
        }
    }
}

fn render_agents_md(snapshot: &AgentsMdSnapshot, text: &str) -> String {
    format!(
        "# AGENTS.md instructions for {}\n\n<INSTRUCTIONS>\n{text}\n</INSTRUCTIONS>",
        snapshot.directory
    )
}

fn render_environment(
    after: &EnvironmentSnapshot,
    before: Option<&EnvironmentSnapshot>,
) -> Option<String> {
    let mut out = String::from("<environment_context>\n");
    let init = out.len();
    if before.is_none_or(|b| b.cwd != after.cwd) {
        push_xml_line(&mut out, "cwd", &after.cwd);
    }
    if before.is_none_or(|b| b.shell != after.shell) {
        push_xml_line(&mut out, "shell", &after.shell);
    }
    if before.is_none_or(|b| b.current_date != after.current_date || b.timezone != after.timezone) {
        push_xml_line(&mut out, "current_date", &after.current_date);
        push_xml_line(&mut out, "timezone", &after.timezone);
        out.push_str("  <filesystem><workspace_roots><root>");
        push_xml_escaped(&mut out, &after.cwd);
        out.push_str(
            "</root></workspace_roots><permission_profile type=\"disabled\"><file_system type=\"unrestricted\" /></permission_profile></filesystem>\n",
        );
    }
    (out.len() != init).then(|| {
        out.push_str("</environment_context>");
        out
    })
}

fn push_xml_line(out: &mut String, tag: &str, value: &str) {
    let _ = write!(out, "  <{tag}>");
    push_xml_escaped(out, value);
    let _ = writeln!(out, "</{tag}>");
}

fn push_xml_escaped(out: &mut String, text: &str) {
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
}

fn between<'a>(text: &'a str, start: &str, end: &str) -> Option<&'a str> {
    let start = text.find(start)? + start.len();
    Some(&text[start..text[start..].find(end)? + start])
}

#[cfg(not(target_family = "wasm"))]
pub(crate) fn detected_execution_environment() -> ExecutionEnvironment {
    ExecutionEnvironment::local()
}

#[cfg(not(target_family = "wasm"))]
impl ExecutionEnvironment {
    #[must_use]
    pub fn local() -> Self {
        match system_timezone() {
            Some(tz) => Self::dated(tz, || {
                nanocode_platform::local_date(nanocode_platform::system_time())
            }),
            None => Self::dated(Arc::<str>::from("Etc/UTC"), || {
                nanocode_platform::utc_date(nanocode_platform::system_time())
            }),
        }
    }
}

#[cfg(target_os = "macos")]
fn system_timezone() -> Option<String> {
    const TZDIR: &str = "/var/db/timezone/zoneinfo/";
    static KNOWN: nanocode_sync::SwapOption<(std::path::PathBuf, String)> =
        nanocode_sync::SwapOption::const_empty();
    if std::env::var_os("TZFILE").is_none()
        && std::env::var_os("TZ").is_none()
        && let Ok(link) = std::fs::read_link("/etc/localtime")
    {
        if let Some(known) = KNOWN.load().as_deref()
            && known.0 == link
        {
            return Some(known.1.clone());
        }
        if let Some(name) = link.to_str().and_then(|l| l.strip_prefix(TZDIR))
            && !name.starts_with("GMT")
            && !name.starts_with("UTC")
            && let Ok(index) = std::fs::read(format!("{TZDIR}tzdata.zi"))
            && index.split(|b| *b == b'\n').any(|line| {
                let mut f = line.split(|b| *b == b' ');
                match f.next() {
                    Some(b"Z") => f.next() == Some(name.as_bytes()),
                    Some(b"L") => f.nth(1) == Some(name.as_bytes()),
                    _ => false,
                }
            })
        {
            let name = name.to_owned();
            KNOWN.store(Some(Arc::new((link, name.clone()))));
            return Some(name);
        }
    }
    nanocode_platform::time_zone_name()
}

#[cfg(all(not(target_family = "wasm"), not(target_os = "macos")))]
use nanocode_platform::time_zone_name as system_timezone;

#[cfg(target_family = "wasm")]
pub(crate) fn detected_execution_environment() -> ExecutionEnvironment {
    ExecutionEnvironment::new(
        nanocode_platform::utc_date(nanocode_platform::system_time()),
        Arc::from("Etc/UTC"),
    )
}
