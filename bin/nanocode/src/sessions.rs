use std::time::{SystemTime, UNIX_EPOCH};

use nanocode::durability::{SessionSummary, TranscriptItem};
use nanocode_executor::JoinHandle;
use nanocode_tui::{
    picker::{Picker, PickerItem},
    transcript::{CellKind, NoticeLevel, ToolStatus, Transcript},
};

use crate::rex::{self, LiveSessions};

pub const PAGE: usize = 100;

pub struct SessionPicker {
    sessions: Vec<SessionSummary>,
    lookup: Option<JoinHandle<Result<LiveSessions, rex::Error>>>,
}

impl Drop for SessionPicker {
    fn drop(&mut self) {
        if let Some(lookup) = &self.lookup {
            lookup.abort();
        }
    }
}

impl SessionPicker {
    pub(crate) fn session_id(&self, index: usize) -> Option<&str> {
        self.sessions
            .get(index)
            .map(|s| s.record.session_id.as_str())
    }

    pub(crate) async fn refresh_live(&mut self, picker: &mut Picker) -> bool {
        let Some(lookup) = &mut self.lookup else {
            return std::future::pending().await;
        };
        let result = lookup.await;
        self.lookup = None;
        let live = match result {
            Ok(Ok(live)) => live,
            Ok(Err(error)) => {
                nanocode_trace::warn!(target: "nanocode", %error, "could not list live Rex sessions");
                return false;
            }
            Err(error) => {
                nanocode_trace::warn!(target: "nanocode", %error, "Rex session lookup task failed");
                return false;
            }
        };
        picker.update_details(|index, detail| {
            let windows: Vec<_> = live
                .windows(self.session_id(index)?)
                .map(|window| format!("Rex tab {window:?}"))
                .collect();
            (!windows.is_empty()).then(|| format!("{} · {detail}", windows.join(" · ")))
        })
    }
}

pub fn age(updated_at_ms: u64) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
    match now.saturating_sub(updated_at_ms) / 1000 {
        s @ 0..60 => format!("{s}s ago"),
        s @ 60..3600 => format!("{}m ago", s / 60),
        s @ 3600..86_400 => format!("{}h ago", s / 3600),
        s => format!("{}d ago", s / 86_400),
    }
}

pub fn title(session: &SessionSummary) -> String {
    session
        .record
        .title
        .as_deref()
        .or(session.preview.as_deref())
        .and_then(|text| text.lines().next())
        .filter(|text| !text.trim().is_empty())
        .map_or_else(|| "(no prompt yet)".into(), str::to_owned)
}

pub fn model(record: &nanocode::durability::SessionRecord) -> String {
    match (
        crate::host::Route::of(record.provider.as_deref()),
        &record.provider,
    ) {
        (Ok(route), _) => route.label(&record.model),
        (Err(_), Some(provider)) => format!("{provider}/{}", record.model),
        (Err(_), None) => record.model.to_string(),
    }
}

pub fn picker(sessions: Vec<SessionSummary>) -> (SessionPicker, Picker) {
    let items = sessions
        .iter()
        .map(|session| {
            PickerItem::choice(title(session)).detail(format!(
                "{} · {} · {}",
                age(session.record.updated_at_ms),
                model(&session.record),
                session.record.session_id
            ))
        })
        .collect();
    let picker = Picker::new("Resume session", items)
        .filterable()
        .footer("type to filter · enter resume · esc cancel");
    let lookup = rex::current_block().map(|_| nanocode_platform::spawn_task(rex::live_sessions()));
    (SessionPicker { sessions, lookup }, picker)
}

pub fn replay(transcript: &mut Transcript, history: Vec<TranscriptItem>) {
    let _span =
        nanocode_trace::info_span!(target: "nanocode", "nc.session.replay", items = history.len())
            .entered();
    let mut mapper = crate::events::EventMapper::default();
    for item in history {
        match item {
            TranscriptItem::User(text) if text.trim_start().starts_with("<turn_aborted>") => {
                transcript.push(CellKind::Notice(
                    NoticeLevel::Warning,
                    "turn interrupted".to_owned(),
                ));
            }
            TranscriptItem::User(text) => match crate::events::background_notices(&text) {
                Some(notices) => {
                    for (level, notice) in notices {
                        transcript.push(CellKind::Notice(level, notice));
                    }
                }
                None => {
                    transcript.push(CellKind::User(
                        crate::side::prompt_display(&text).to_owned(),
                    ));
                }
            },
            TranscriptItem::Assistant(text) => {
                transcript.push(CellKind::Assistant(text));
            }
            TranscriptItem::Reasoning(text) if !text.trim().is_empty() => {
                transcript.push(CellKind::Reasoning(text));
            }
            TranscriptItem::Reasoning(_) => {}
            TranscriptItem::Tool {
                call_id,
                name,
                arguments,
                parent_call_id,
            } => {
                mapper.replay_tool_call(
                    transcript,
                    &call_id,
                    &name,
                    &arguments,
                    parent_call_id.as_deref(),
                );
            }
            TranscriptItem::ToolResult {
                call_id,
                output,
                outcome,
            } => {
                mapper.replay_tool_result(
                    transcript,
                    &call_id,
                    output,
                    matches!(outcome, nanocode::agent::session::ToolOutcome::Failed),
                );
            }
        }
    }
    transcript.finish_running_tools(ToolStatus::Completed);
}

pub const fn user_facing(origin: nanocode::Origin) -> bool {
    matches!(
        origin,
        nanocode::Origin::Root | nanocode::Origin::Fork | nanocode::Origin::Branch
    )
}
