use crate::app::{App, AppEvent};
use nanocode::{
    antigravity::{AuthMethod, DEFAULT_MODEL},
    claude::{ClaudeHomeLogin, subscription::ClaudeSubscriptionStatus},
    codex::auth::{ChatGptLogin, chatgpt_account_file, chatgpt_auth_file},
};
use nanocode_sync::mpsc::{Receiver, UnboundedSender, WeakSender, channel, unbounded_channel};
use nanocode_tui::transcript::NoticeLevel;
fn send(tx: &UnboundedSender<AppEvent>, level: NoticeLevel, text: impl Into<String>) {
    drop(tx.send(AppEvent::Notice(level, text.into())));
}
fn finish(tx: &UnboundedSender<AppEvent>, prefix: &str, result: Result<String, String>) {
    match result {
        Ok(msg) => send(tx, NoticeLevel::Info, msg),
        Err(e) => send(tx, NoticeLevel::Error, format!("{prefix}: {e}")),
    }
}
impl App {
    pub(crate) fn login(&mut self, argument: &str) {
        let _span = nanocode_trace::info_span!(target: "nanocode", "nc.action", action.name = "login", session.id = self.agent.as_ref().map(|a| a.session_id())).entered();
        let trimmed = argument.trim();
        let (provider, rest) = trimmed
            .split_once(char::is_whitespace)
            .unwrap_or((trimmed, ""));
        let (provider, account) = match provider.split_once('@') {
            Some((p, a)) => (p, Some(a.to_owned())),
            None => (provider, None),
        };
        let rest = rest.trim();
        match provider {
            "codex" | "chatgpt" | "openai" => self.login_pasting(Pasting::Codex, account, rest),
            "claude" | "anthropic" => self.login_pasting(Pasting::Claude, account, rest),
            _ if account.is_some() => self.notice(NoticeLevel::Info, "named accounts work with /login claude@NAME and /login codex@NAME"),
            "tempo" => self.wallet(""),
            "opencode" | "opencode-go" => {
                let tx = self.tx.clone();
                nanocode_platform::spawn_task(async move {
                    let res = opencode(&tx).await;
                    finish(&tx, "login opencode", res);
                });
            }
            "antigravity" => self.login_google(rest, Some(AuthMethod::Antigravity)),
            "google-ai-plan" => self.login_google(rest, Some(AuthMethod::GoogleAiPlan)),
            "vertex" => self.login_google(rest, Some(AuthMethod::Vertex)),
            "google" | "gemini" => {
                let (m, cb) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
                match m {
                    "antigravity" => self.login_google(cb.trim(), Some(AuthMethod::Antigravity)),
                    "plan" | "google-ai-plan" => self.login_google(cb.trim(), Some(AuthMethod::GoogleAiPlan)),
                    "vertex" => self.login_google(cb.trim(), Some(AuthMethod::Vertex)),
                    _ => self.login_google(rest, None),
                }
            }
            _ => self.notice(
                NoticeLevel::Info,
                "usage: /login codex[@NAME]|claude[@NAME]|google|antigravity|google-ai-plan|vertex|tempo|opencode",
            ),
        }
    }
    fn login_pasting(&mut self, login: Pasting, account: Option<String>, callback: &str) {
        let pending = match login {
            Pasting::Codex => &mut self.codex_callbacks,
            Pasting::Claude => &mut self.claude_callbacks,
        };
        let waiting = pending.as_ref().and_then(WeakSender::upgrade);
        let (name, cmd) = (login.name(), login.command(account.as_deref()));
        match (waiting, callback.is_empty()) {
            (Some(cbs), false) => {
                if cbs.try_send(callback.to_owned()).is_err() {
                    self.notice(NoticeLevel::Info, format!("{name} sign-in is processing a callback"));
                }
            }
            (Some(_), true) => self.notice(
                NoticeLevel::Info,
                format!("{name} sign-in is already running. Finish it in the browser or paste the authorization response with {cmd}."),
            ),
            (None, false) => self.notice(NoticeLevel::Info, format!("Start a {name} sign-in with {cmd} before pasting a response.")),
            (None, true) => {
                let (sender, receiver) = channel(1);
                *pending = Some(sender.downgrade());
                let tx = self.tx.clone();
                nanocode_platform::spawn_task(async move {
                    let (prefix, res) = match login {
                        Pasting::Codex => ("login codex", codex(&tx, receiver, account).await),
                        Pasting::Claude => ("login claude", claude(&tx, receiver, account).await),
                    };
                    finish(&tx, prefix, res);
                    drop(sender);
                });
            }
        }
    }
    fn login_google(&mut self, code: &str, method: Option<AuthMethod>) {
        let waiting = self
            .google_codes
            .as_ref()
            .and_then(nanocode_sync::mpsc::WeakUnboundedSender::upgrade);
        match (waiting, code.is_empty()) {
            (Some(codes), false) => {
                drop(codes.send(code.to_owned()));
                self.notice(NoticeLevel::Info, "sent the authorization response to the pending Google sign-in");
            }
            (Some(_), true) => self.notice(
                NoticeLevel::Info,
                "a Google sign-in is already running: finish it in the browser, or use the paste instructions shown when it started",
            ),
            (None, false) => self.notice(
                NoticeLevel::Info,
                "no Google sign-in is waiting for an authorization response; /login google or /login antigravity starts one",
            ),
            (None, true) => {
                let (codes, waiting) = unbounded_channel();
                self.google_codes = Some(codes.downgrade());
                let ag = self.model.family().as_str() == nanocode::antigravity::FAMILY;
                let model = if ag { self.model.as_str().to_owned() } else { DEFAULT_MODEL.to_owned() };
                let next = match (ag, self.agent.is_none()) {
                    (true, true) => "/new starts a session that uses it".to_owned(),
                    (true, false) => "restart nanocode to use it in a new session".to_owned(),
                    (false, _) => format!("restart with nanocode -m {model} to use it"),
                };
                let (tx, host) = (self.tx.clone(), self.host.clone());
                nanocode_platform::spawn_task(async move {
                    let res = google(&tx, host, method, model, next, (codes, waiting)).await;
                    finish(&tx, "login google", res);
                });
            }
        }
    }
    pub(crate) fn pass(&mut self, argument: &str) {
        match self.host.config.clients.answering() {
            Some(answer) => {
                if let Some(reply) = answer(argument) {
                    self.notice(NoticeLevel::Info, format!("pass: {reply}"));
                }
            }
            None => self.notice(
                NoticeLevel::Info,
                "pass: no MPP service can ask for an email pass in this session",
            ),
        }
    }
    pub(crate) fn save_defaults(&mut self, argument: &str) {
        if argument.is_empty() && self.starting && self.pending_switch.is_none() {
            self.flash("wait for the session settings to finish applying, then run /default");
            return;
        }
        let selection = argument.is_empty().then(|| {
            self.pending_switch
                .clone()
                .unwrap_or_else(|| (self.model.clone(), self.thinking, self.tier, self.route))
        });
        let words = if argument.eq_ignore_ascii_case("show") {
            Vec::new()
        } else {
            argument.split_whitespace().map(str::to_owned).collect()
        };
        let (clients, home, tx) = (
            self.host.config.clients.clone(),
            self.home.clone(),
            self.tx.clone(),
        );
        let task = async move {
            let report = match selection {
                Some((m, t, tier, r)) => {
                    crate::defaults::save_selection(&m, r, t, tier, &clients, &home).await
                }
                None => crate::defaults::run(&words, &clients, &home).await,
            };
            finish(
                &tx,
                "default",
                report
                    .map(|r| format!("defaults for new sessions:\n{}", r.trim_end()))
                    .map_err(|e| e.to_string()),
            );
        };
        if argument.is_empty() {
            nanocode_platform::spawn_joined(&mut self.submissions, task);
        } else {
            nanocode_platform::spawn_task(task);
        }
    }
}
#[derive(Clone, Copy)]
enum Pasting {
    Codex,
    Claude,
}
impl Pasting {
    const fn name(self) -> &'static str {
        match self {
            Self::Codex => "ChatGPT",
            Self::Claude => "Claude",
        }
    }
    fn command(self, account: Option<&str>) -> String {
        let p = match self {
            Self::Codex => "codex",
            Self::Claude => "claude",
        };
        match account {
            Some(a) => format!("/login {p}@{a}"),
            None => format!("/login {p}"),
        }
    }
    fn instructions(self, url: &str, account: Option<&str>) -> String {
        format!(
            "{}\nIf the browser cannot connect to localhost after sign-in, copy its address and paste it here with {} URL.",
            browse(&format!("{} sign-in", self.name()), url),
            self.command(account)
        )
    }
}
async fn codex(
    tx: &UnboundedSender<AppEvent>,
    mut callbacks: Receiver<String>,
    account: Option<String>,
) -> Result<String, String> {
    let path = match &account {
        Some(a) => chatgpt_account_file(a).map_err(|e| e.to_string()),
        None => chatgpt_auth_file().map_err(|e| e.to_string()),
    }?;
    let login = ChatGptLogin::start_with_paste_fallback(path)
        .await
        .map_err(|e| e.to_string())?;
    let text = if login.requires_paste() {
        format!(
            "{}\nLocal callback ports are unavailable. After sign-in, copy the localhost address from the browser and paste it here with {} URL.",
            browser_notice("ChatGPT sign-in", login.authorization_url(), false),
            Pasting::Codex.command(account.as_deref()),
        )
    } else {
        Pasting::Codex.instructions(login.authorization_url(), account.as_deref())
    };
    send(tx, NoticeLevel::Info, text);
    let status = login
        .complete_with_paste(async move { callbacks.recv().await })
        .await
        .map_err(|e| e.to_string())?;
    let extra = if account.is_some() {
        "; restart nanocode to add it to the ChatGPT credential pool"
    } else {
        ""
    };
    Ok(format!(
        "signed in to ChatGPT as {}{extra}",
        status.email.unwrap_or(status.account_id)
    ))
}
async fn claude(
    tx: &UnboundedSender<AppEvent>,
    mut callbacks: Receiver<String>,
    account: Option<String>,
) -> Result<String, String> {
    let login = match &account {
        Some(a) => ClaudeHomeLogin::start_account_with_paste_fallback(a).await,
        None => ClaudeHomeLogin::start_with_paste_fallback().await,
    }
    .map_err(|e| e.to_string())?;
    let text = if login.requires_paste() {
        format!(
            "{}\nThe local callback listener is unavailable. After sign-in, paste the full code shown in the browser with {} CODE.",
            browse("Claude sign-in", login.authorization_url()),
            Pasting::Claude.command(account.as_deref()),
        )
    } else {
        Pasting::Claude.instructions(login.authorization_url(), account.as_deref())
    };
    send(tx, NoticeLevel::Info, text);
    match login
        .complete_with_paste(async move { callbacks.recv().await })
        .await
        .map_err(|e| e.to_string())?
    {
        ClaudeSubscriptionStatus::Authenticated { .. } => Ok(match &account {
            Some(a) => format!("signed in to Claude as {a}; it joins the Claude credential pool"),
            None => "signed in to Claude".to_owned(),
        }),
        status => Err(format!("ended as {status:?}")),
    }
}
async fn google(
    tx: &UnboundedSender<AppEvent>,
    host: crate::host::Host,
    method: Option<AuthMethod>,
    model: String,
    next: String,
    codes: (
        UnboundedSender<String>,
        nanocode_sync::mpsc::UnboundedReceiver<String>,
    ),
) -> Result<String, String> {
    let mut report = crate::setup::Report::Notices {
        events: tx.clone(),
        codes: Some(codes),
    };
    let config = match method {
        Some(m) => {
            let mut c = host.config.google.config();
            c.method = Some(m);
            c
        }
        None => crate::setup::login_config(host.config.google.resolved_config().await?),
    };
    let account = crate::setup::google(&config, &model, &mut report)
        .await
        .map_err(|e| e.to_string())?;
    host.reset_google_connection();
    Ok(match config.method {
        Some(AuthMethod::GoogleAiPlan) => {
            format!(
                "signed in to the Google AI plan; restart with nanocode -m {model} --google-auth google-ai-plan to use it"
            )
        }
        Some(AuthMethod::Antigravity) => format!(
            "signed in to Antigravity; choose {DEFAULT_MODEL} in /model for a new session; restart with --google-auth antigravity to override another Google route"
        ),
        _ => {
            let next = if method == Some(AuthMethod::Vertex) {
                format!("restart with nanocode -m {model} --google-auth vertex to use it")
            } else {
                next
            };
            format!("signed in to Google Cloud: Vertex AI project {account} serves {model}; {next}")
        }
    })
}
async fn opencode(tx: &UnboundedSender<AppEvent>) -> Result<String, String> {
    let login = crate::opencode_console::DeviceLogin::start().await?;
    send(
        tx,
        NoticeLevel::Info,
        format!(
            "{}\nCheck that it shows {}",
            browse("OpenCode sign-in", login.url()),
            login.user_code()
        ),
    );
    login.complete().await?;
    Ok("signed in to OpenCode; restart nanocode to run opencode-go/<model> on your OpenCode Go subscription".to_owned())
}
pub(crate) fn opens_browser(no_browser: bool) -> bool {
    !no_browser && !crate::extras::over_ssh()
}
pub(crate) fn browse(page: &str, url: &str) -> String {
    browse_if(page, url, opens_browser(false))
}
pub(crate) fn browse_if(page: &str, url: &str, open: bool) -> String {
    browser_notice(page, url, open && crate::extras::open_url(url))
}
pub(crate) fn browser_notice(page: &str, url: &str, opened: bool) -> String {
    if opened {
        format!("Opened {page} in your browser. If it did not appear, visit\n{url}")
    } else {
        format!("Visit this URL for {page}\n{url}")
    }
}
