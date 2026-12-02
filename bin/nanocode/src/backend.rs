use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use nanocode::{AgentUpdate, PromptRoute, SessionTitle};
use nanocode_sync::mpsc::{UnboundedSender, unbounded_channel};
use serde::Deserialize;
use serde_json::{Value, json};

use super::*;

const PROTOCOL_VERSION: u32 = 1;

#[inline(never)]
pub(super) fn backend(
    args: Box<SessionArgs>,
    clients: ModelClients,
) -> nanocode_sync::future::BoxFuture<'static, Result<()>> {
    Box::pin(async move {
        let name = crate::naming::chosen_title(&args)?;
        let prepared = prepare(
            &args,
            clients,
            &mut |message| {
                eprintln!("nanocode: {message}");
            },
            true,
        )
        .boxed()
        .await?;
        let (tx, mut output) = unbounded_channel();
        let sink = Sink(tx);
        let mut runner_events = prepared.runner_events;
        nanocode_platform::spawn_task({
            let sink = sink.clone();
            async move {
                while let Some(event) = runner_events.recv().await {
                    if let Some(failure) = runner_failure(&event) {
                        sink.notice("error", failure);
                    }
                }
            }
        });
        let host = prepared.host;
        if let Some(mut updates) = host.runtime.take_subagent_updates() {
            let sink = sink.clone();
            nanocode_platform::spawn_task(async move {
                while let Some(scoped) = updates.recv().await {
                    let update = match scoped.update {
                        AgentUpdate::Added(agent) => json!({ "kind": "added", "agent": agent }),
                        AgentUpdate::Event { id, parent, event } => {
                            json!({ "kind": "event", "id": id, "parent": parent, "event": event })
                        }
                        AgentUpdate::Status { id, status } => {
                            json!({ "kind": "status", "id": id, "status": status })
                        }
                        AgentUpdate::Completion {
                            id,
                            status,
                            revision,
                        } => {
                            json!({ "kind": "completion", "id": id, "status": status, "revision": revision })
                        }
                        AgentUpdate::Message(message) => {
                            json!({ "kind": "message", "message": message })
                        }
                    };
                    sink.frame(
                        "backend.subagent",
                        json!({
                            "root_session_id": scoped.root_session_id,
                            "detach": scoped.detach,
                            "update": update,
                        }),
                    );
                }
            });
        }
        let ready = start_or_resume(
            &host,
            &args,
            prepared.model,
            prepared.route,
            prepared.thinking,
            prepared.tier,
        )
        .boxed()
        .await?;
        let title = match name {
            Some(title) => ready.agent.set_title(SessionTitle::Chosen(title)).await?,
            None => ready.agent.title().await.ok().flatten(),
        };
        sink.frame(
            "backend.ready",
            json!({
                "session_id": ready.agent.session_id(),
                "title": title,
                "model": ready.route.label(&ready.model),
                "harness": ready.model.family().as_str(),
                "thinking": ready.thinking.as_str(),
                "tier": ready.tier.as_str(),
                "workspace": host.config.workspace,
                "has_history": ready.history.is_some(),
                "protocol_version": PROTOCOL_VERSION,
            }),
        );
        if let Some(items) = ready.history {
            sink.frame("backend.history", json!({ "items": items }));
        }
        if let Some(reason) = host.runtime.computer_use_unavailable() {
            sink.notice(
                "warning",
                format!("computer use unavailable, continuing without it: {reason}"),
            );
        }
        let mut events = ready.events;
        nanocode_platform::spawn_task({
            let sink = sink.clone();
            async move {
                while let Some(event) = events.recv().await {
                    if let Ok(line) = serde_json::to_string(&event) {
                        sink.line(line);
                    }
                }
            }
        });
        if let Some(mut notices) = host.config.clients.notifying() {
            let sink = sink.clone();
            nanocode_platform::spawn_task(async move {
                while let Some(notice) = notices.next().await {
                    sink.notice("info", notice);
                }
            });
        }
        let session = Arc::new(Session {
            agent: ready.agent,
            host,
            model: ready.model,
            route: ready.route,
            sink,
            titled: AtomicBool::new(title.is_some()),
        });
        for pending in ready.pending {
            session
                .sink
                .notice("info", format!("resuming interrupted turn {}", pending.id));
            session.watch(
                session
                    .agent
                    .prompt(nanocode::PromptRequest::new(pending.prompt).request_id(&pending.id))
                    .await?,
            );
        }
        if let Some(prompt) = args
            .prompt
            .as_deref()
            .filter(|prompt| !prompt.trim().is_empty())
        {
            session
                .sink
                .respond(&Value::Null, session.prompt(prompt, &[]).await);
        }
        let (tx, mut input) = unbounded_channel::<String>();
        std::thread::spawn(move || {
            for line in std::io::stdin().lines().map_while(std::io::Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        nanocode_platform::spawn_task(async move {
            while let Some(line) = input.recv().await {
                if line.trim().is_empty() {
                    continue;
                }
                let request = serde_json::from_str::<Value>(&line);
                let id = request
                    .as_ref()
                    .ok()
                    .and_then(|request| request.get("id").cloned())
                    .unwrap_or_default();
                let command = match request.and_then(Command::deserialize) {
                    Ok(command) => command,
                    Err(error) => {
                        session
                            .sink
                            .respond(&id, Err(format!("invalid command: {error}").into()));
                        continue;
                    }
                };
                match command {
                    Command::Shutdown => {
                        session.sink.respond(&id, Ok(json!({})));
                        break;
                    }
                    Command::SideQuestion { .. } | Command::Compact => {
                        let session = session.clone();
                        nanocode_platform::spawn_task(async move {
                            session.sink.respond(&id, session.handle(command).await);
                        });
                    }
                    command => session.sink.respond(&id, session.handle(command).await),
                }
            }
            for error in [
                session.agent.flush().await.map_err(host::Error::from),
                session
                    .host
                    .runtime
                    .shutdown()
                    .await
                    .map_err(host::Error::from),
                host::archive(&session.host.config).boxed().await,
            ]
            .into_iter()
            .filter_map(Result::err)
            {
                session.sink.notice("error", error);
            }
            drop(
                session.sink.0.send(Out::Close(
                    json!({ "type": "backend.closed", "payload": { "reason": "shutdown" } })
                        .to_string(),
                )),
            );
        });
        let mut stdout = std::io::BufWriter::new(std::io::stdout());
        while let Some(message) = output.recv().await {
            let (Out::Line(line) | Out::Close(line)) = &message;
            stdout.write_all(line.as_bytes())?;
            stdout.write_all(b"\n")?;
            if matches!(message, Out::Close(_)) {
                break;
            }
            if output.is_empty() {
                stdout.flush()?;
            }
        }
        stdout.flush()?;
        Ok(())
    })
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Command {
    Prompt {
        #[serde(default)]
        text: String,
        #[serde(default)]
        images: Vec<PathBuf>,
    },
    Cancel,
    SetThinking {
        thinking: String,
    },
    SetTier {
        tier: String,
    },
    Compact,
    SideQuestion {
        question: String,
    },
    SetTitle {
        title: String,
    },
    Answer {
        text: String,
    },
    Shutdown,
}

struct Session {
    agent: nanocode::Agent,
    host: Host,
    model: ModelSelection,
    route: host::Route,
    sink: Sink,
    titled: AtomicBool,
}

impl Session {
    async fn handle(&self, command: Command) -> Result<Value> {
        Ok(match command {
            Command::Prompt { text, images } => self.prompt(&text, &images).await?,
            Command::Cancel => {
                self.agent.cancel_active_turn().await?;
                json!({})
            }
            Command::SetThinking { thinking } => {
                let thinking = host::parse_thinking(&thinking)?;
                self.model
                    .capabilities(nanocode::ModelTransport::Native)
                    .check_thinking(thinking)?;
                self.agent.set_thinking(thinking).await?;
                json!({ "thinking": thinking.as_str() })
            }
            Command::SetTier { tier } => {
                let tier = host::parse_tier(&tier)?;
                self.model
                    .capabilities(nanocode::ModelTransport::Native)
                    .check_service_tier(tier)?;
                app::apply_tier(&self.agent, &self.model, tier).await?;
                json!({ "tier": tier.as_str() })
            }
            Command::Compact => {
                if let Some(gateway) = &self.host.config.gateway
                    && self.route == host::Route::Native
                    && !gateway.compacts(&self.model)
                {
                    return Err(format!(
                        "the {} gateway does not support compaction",
                        gateway.name()
                    )
                    .into());
                }
                self.agent.compact().await?;
                json!({})
            }
            Command::SideQuestion { question } => {
                json!({ "answer": self.agent.side_question(question).await?.text() })
            }
            Command::SetTitle { title } => {
                let title = self.agent.set_title(SessionTitle::Chosen(title)).await?;
                self.titled.store(true, Ordering::Relaxed);
                self.sink.frame("backend.title", json!({ "title": title }));
                json!({ "title": title })
            }
            Command::Answer { text } => {
                let answer = self
                    .host
                    .config
                    .clients
                    .answering()
                    .ok_or("this session takes no answers")?;
                json!({ "reply": answer(&text) })
            }
            Command::Shutdown => unreachable!("shutdown ends the command loop"),
        })
    }

    async fn prompt(&self, text: &str, images: &[PathBuf]) -> Result<Value> {
        let blank = text.trim().is_empty();
        if blank && images.is_empty() {
            return Err("prompt needs \"text\" or \"images\"".into());
        }
        let route = self
            .agent
            .route_prompt(crate::extras::prompt_for(text, images))
            .await?;
        if !blank && !self.titled.swap(true, Ordering::Relaxed) {
            let (agent, sink, prompt) = (self.agent.clone(), self.sink.clone(), text.to_owned());
            nanocode_platform::spawn_task(async move {
                let titled = match agent.generate_title(prompt).await {
                    Ok(Some(title)) => agent.set_title(SessionTitle::Generated(title)).await,
                    outcome => outcome,
                };
                if let Ok(Some(title)) = titled {
                    sink.frame("backend.title", json!({ "title": title }));
                }
            });
        }
        Ok(match route {
            PromptRoute::Steered => json!({ "route": "steered" }),
            PromptRoute::Started(turn) => {
                let reply = json!({ "route": "started", "turn_id": turn.id() });
                self.watch(turn);
                reply
            }
        })
    }

    fn watch(&self, turn: nanocode::agent::Turn) {
        let sink = self.sink.clone();
        nanocode_platform::spawn_task(async move {
            match turn.result().await {
                Ok(_) | Err(nanocode::NanocodeError::TurnCancelled) => {}
                Err(error) => sink.notice("error", error),
            }
        });
    }
}

#[derive(Clone)]
struct Sink(UnboundedSender<Out>);

impl Sink {
    fn line(&self, line: String) {
        drop(self.0.send(Out::Line(line)));
    }

    fn frame(&self, kind: &str, payload: Value) {
        self.line(json!({ "type": kind, "payload": payload }).to_string());
    }

    fn notice(&self, level: &str, text: impl std::fmt::Display) {
        self.frame(
            "backend.notice",
            json!({ "level": level, "text": text.to_string() }),
        );
    }

    fn respond(&self, id: &Value, result: Result<Value>) {
        self.line(
            match result {
                Ok(result) => json!({ "type": "backend.response", "id": id, "ok": true, "result": result }),
                Err(error) => json!({ "type": "backend.response", "id": id, "ok": false, "error": error.to_string() }),
            }
            .to_string(),
        );
    }
}

enum Out {
    Line(String),
    Close(String),
}
