use crate::{
    app::AppEvent,
    cli::{LoginArgs, SetupArgs, SetupCommand},
    custom_endpoint::env as lookup,
    host::Result,
    login::{browse, browse_if, browser_notice, opens_browser},
};
use nanocode::antigravity::{
    Auth, AuthMethod, Client, DEFAULT_MODEL, Endpoint, GoogleAuth, GoogleConfig,
    PLAN_CALLBACK_PATH, PLAN_LOGIN_COMMAND, PlanClient, PlanLogin, PlanStore, Probe, Project,
    Projects, RetryPolicy, Route, SUBSCRIPTION_REDIRECT_URI, Saved, Store, SubscriptionLogin,
    SubscriptionStore, VERTEX_GLOBAL_LOCATION, VERTEX_SERVICE,
};
use nanocode_executor::{TcpListener, TcpStream};
use nanocode_http::Method;
use nanocode_io::{AsyncReadExt as _, AsyncWriteExt as _};
use nanocode_sync::mpsc::{UnboundedReceiver, UnboundedSender};
use nanocode_tui::transcript::NoticeLevel;
use std::{
    io::{BufRead, IsTerminal, Write},
    net::Ipv4Addr,
    path::Path,
    process::{Command, Stdio},
    sync::Arc,
    time::Duration,
};
const GCLOUD: &str = "gcloud";
const SIGN_IN_PAGE: &str = "Google Cloud sign-in";
const COUNT_TOKENS_BODY: &str = r#"{"contents":[{"role":"user","parts":[{"text":"ping"}]}]}"#;
const GENERATE_BODY: &str = r#"{"contents":[{"role":"user","parts":[{"text":"ping"}]}],"generationConfig":{"maxOutputTokens":1}}"#;
const API_KEY_HELP: &str = "To use a Gemini API key instead, create one at https://aistudio.google.com/apikey and run GEMINI_API_KEY=... nanocode -m gemini-4-neon (gemini-4-neon needs a paid-tier key: enable billing for the key's project in AI Studio).";
const SUBSCRIPTION_WARNING: &str = "Warning: Google consumer subscription access through third-party clients is unsupported and can restrict Antigravity or Gemini CLI access for your account. Continue only if you accept that risk. This is not Vertex AI billing setup.";
const SIGNED_IN_HTML: &str = "<!doctype html><title>nanocode</title><p>Signed in to the Google AI plan. You can close this tab and return to nanocode.</p>";
const FAILED_HTML: &str = "<!doctype html><title>nanocode</title><p>The Google AI plan sign-in failed. Return to nanocode for the reason.</p>";
pub(crate) enum Report {
    Terminal,
    Notices {
        events: UnboundedSender<AppEvent>,
        codes: Option<(UnboundedSender<String>, UnboundedReceiver<String>)>,
    },
}
impl Report {
    fn say(&self, text: impl Into<String>) {
        match self {
            Self::Terminal => eprintln!("{}", text.into()),
            Self::Notices { events, .. } => {
                drop(events.send(AppEvent::Notice(NoticeLevel::Info, text.into())));
            }
        }
    }
    fn release_codes(&mut self) {
        if let Self::Notices { codes, .. } = self {
            codes.take();
        }
    }
}
pub(crate) fn login_config(mut config: GoogleConfig) -> GoogleConfig {
    if config.method.is_some() {
        return config;
    }
    let key = lookup("GEMINI_API_KEY").or_else(|| lookup("GOOGLE_API_KEY"));
    let vertex_env = [
        "GOOGLE_CLOUD_PROJECT",
        "GOOGLE_CLOUD_LOCATION",
        "GOOGLE_APPLICATION_CREDENTIALS",
        "GOOGLE_OAUTH_ACCESS_TOKEN",
    ];
    config.method = Some(if lookup("AGY_LLM_GATEWAY_URL").is_some() {
        AuthMethod::Gateway
    } else if lookup("GOOGLE_GENAI_USE_VERTEXAI")
        .is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "true" | "1" | "yes"))
    {
        if config.project.is_none() && lookup("GOOGLE_CLOUD_PROJECT").is_none() && key.is_some() {
            AuthMethod::VertexExpress
        } else {
            AuthMethod::Vertex
        }
    } else if key.is_some() {
        AuthMethod::ApiKey
    } else if config.project.is_some()
        || config.location.is_some()
        || vertex_env.iter().any(|n| lookup(n).is_some())
    {
        AuthMethod::Vertex
    } else {
        AuthMethod::Antigravity
    });
    config
}
pub(crate) async fn login(args: LoginArgs) -> Result<()> {
    let config = login_config(args.google.config());
    match config.method {
        Some(AuthMethod::GoogleAiPlan) => {
            plan_login(&mut Report::Terminal, opens_browser(args.no_browser)).await?;
            eprintln!(
                "Signed in to the Google AI plan. Run: nanocode -m {DEFAULT_MODEL} --google-auth google-ai-plan"
            );
        }
        Some(AuthMethod::Antigravity) => {
            subscription_login(&mut Report::Terminal, opens_browser(args.no_browser)).await?;
            eprintln!(
                "Signed in to Antigravity. Run: nanocode -m {DEFAULT_MODEL}\nUse --google-auth antigravity to override configured Google API keys, gateways or Vertex settings."
            );
        }
        _ if args.no_browser => {
            return Err("--no-browser requires subscription login; use nanocode login antigravity --no-browser".into());
        }
        _ => {
            google(&config, DEFAULT_MODEL, &mut Report::Terminal).await?;
            eprintln!("Done. Run: nanocode -m {DEFAULT_MODEL} --google-auth vertex");
        }
    }
    Ok(())
}
pub async fn setup(args: SetupArgs) -> Result<()> {
    let SetupCommand::Google {
        google: g,
        model,
        check: is_check,
        no_browser,
    } = args.command;
    let config = g.config();
    let model = model.unwrap_or_else(|| DEFAULT_MODEL.to_owned());
    if no_browser
        && !matches!(
            config.method,
            Some(AuthMethod::Antigravity | AuthMethod::GoogleAiPlan)
        )
    {
        return Err("--no-browser requires --google-auth antigravity or google-ai-plan".into());
    }
    if is_check {
        return check(&config, &model).await;
    }
    if config.method == Some(AuthMethod::GoogleAiPlan) {
        plan_login(&mut Report::Terminal, opens_browser(no_browser)).await?;
        eprintln!(
            "Done. Run: nanocode -m {model} --google-auth google-ai-plan\nCheck with nanocode setup google --google-auth google-ai-plan --check."
        );
        return Ok(());
    }
    if no_browser {
        subscription_login(&mut Report::Terminal, false).await?;
    } else {
        google(&config, &model, &mut Report::Terminal).await?;
    }
    if config.method == Some(AuthMethod::Antigravity) {
        eprintln!(
            "Done. Run: nanocode -m {model}\nUse --google-auth antigravity to override configured Google API keys, gateways or Vertex settings.\nCheck with nanocode setup google --google-auth antigravity --check. Subscription access is separate from Vertex AI billing."
        );
    } else {
        eprintln!(
            "Done. Run: nanocode -m {model}\nOverride with --google-project or GOOGLE_CLOUD_PROJECT; check with nanocode setup google --check."
        );
    }
    Ok(())
}
async fn ask(question: String) -> Option<String> {
    if !std::io::stdin().is_terminal() {
        return None;
    }
    nanocode_platform::spawn_blocking(move || {
        eprint!("{question} ");
        drop(std::io::stderr().flush());
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).ok()?;
        Some(line.trim().to_owned())
    })
    .await
    .ok()
    .flatten()
}
async fn adc_login(gcloud: Option<&Path>, report: &mut Report) -> Result<()> {
    let browser = if opens_browser(false) {
        "--launch-browser"
    } else {
        "--no-launch-browser"
    };
    let args = ["auth", "application-default", "login", browser];
    let cmd = format!("{GCLOUD} {}", args.join(" "));
    let Some(gcloud) = gcloud.map(Path::to_path_buf) else {
        return Err(format!("gcloud is not installed: install the Google Cloud CLI (https://cloud.google.com/sdk/docs/install), then run {cmd}, or use a Gemini API key. {API_KEY_HELP}").into());
    };
    report.say(format!("Running {cmd} ..."));
    if let Report::Notices { events, codes } = report {
        let codes = codes
            .take()
            .ok_or("the Google sign-in has no way to take a verification code")?;
        let events = events.clone();
        return nanocode_platform::spawn_blocking(move || {
            piped_adc_login(&gcloud, args, &events, codes)
        })
        .await?;
    }
    let status =
        nanocode_platform::spawn_blocking(move || Command::new(gcloud).args(args).status())
            .await??;
    status
        .success()
        .then_some(())
        .ok_or_else(|| format!("{cmd} failed ({status})").into())
}
fn piped_adc_login(
    gcloud: &Path,
    args: [&str; 4],
    events: &UnboundedSender<AppEvent>,
    (holder, mut codes): (UnboundedSender<String>, UnboundedReceiver<String>),
) -> Result<()> {
    let mut child = Command::new(gcloud)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let (Some(mut stdin), Some(stdout), Some(stderr)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        return Err(format!("{GCLOUD} started without its pipes").into());
    };
    let read = |pipe: Box<dyn std::io::Read + Send>| {
        let (mut console, mut errors) = (false, Vec::new());
        for line in std::io::BufReader::new(pipe)
            .lines()
            .map_while(std::result::Result::ok)
        {
            let line = line.trim();
            if line.starts_with("Go to the following link") {
                console = true;
            } else if line.starts_with("Your browser has been opened") {
                console = false;
            } else if line.starts_with("https://") {
                let text = if console {
                    format!(
                        "{}\nThen paste the verification code it shows with /login vertex CODE",
                        browse(SIGN_IN_PAGE, line)
                    )
                } else {
                    browser_notice(SIGN_IN_PAGE, line, true)
                };
                drop(events.send(AppEvent::Notice(NoticeLevel::Info, text)));
            } else if line.starts_with("ERROR") {
                errors.push(line.to_owned());
            }
        }
        errors
    };
    let (status, errors) = std::thread::scope(move |s| {
        s.spawn(move || {
            while let Some(code) = codes.blocking_recv() {
                if writeln!(stdin, "{}", code.trim())
                    .and_then(|()| stdin.flush())
                    .is_err()
                {
                    break;
                }
            }
        });
        let out = s.spawn(move || read(Box::new(stdout)));
        let err = s.spawn(move || read(Box::new(stderr)));
        let status = child.wait();
        drop(holder);
        let mut errors = out.join().unwrap_or_default();
        errors.extend(err.join().unwrap_or_default());
        (status, errors)
    });
    let status = status?;
    if status.success() {
        return Ok(());
    }
    let sep = if errors.is_empty() { "" } else { ": " };
    Err(format!(
        "{GCLOUD} {} failed ({status}){sep}{}; to sign in outside nanocode, run it in a terminal, then /login vertex again",
        args.join(" "),
        errors.join("; ")
    )
    .into())
}
async fn credentials(
    sender: &Arc<dyn nanocode_http::layer::Sender>,
    gcloud: Option<&Path>,
    report: &mut Report,
) -> Result<GoogleAuth> {
    let found = GoogleAuth::discover(&lookup, Arc::clone(sender)).await;
    let failure = match &found {
        Ok(auth) => match auth.token().await {
            Ok(_) => return Ok(found.unwrap()),
            Err(e) => format!(
                "the {} credentials from {} could not get a token: {e}",
                auth.kind().name(),
                auth.origin()
            ),
        },
        Err(e) => format!("no Application Default Credentials: {e}"),
    };
    report.say(failure.clone());
    if found.as_ref().is_ok_and(|auth| !auth.kind().is_user()) {
        return Err(failure.into());
    }
    adc_login(gcloud, report).await?;
    let auth = GoogleAuth::discover(&lookup, Arc::clone(sender))
        .await
        .map_err(|e| e.to_string())?;
    auth.token().await.map_err(|e| e.to_string())?;
    Ok(auth)
}
async fn remember(
    store: &Store,
    auth: &GoogleAuth,
    project: &str,
    location: &str,
    model: &str,
    report: &Report,
) {
    let saved = Saved {
        project: project.to_owned(),
        location: location.to_owned(),
        model: model.to_owned(),
    };
    match store.save(&auth.identity(), saved).await {
        Ok(path) => report.say(format!("Saved {project} ({location}) in {path}.")),
        Err(e) => report.say(format!("Could not save the choice: {e}")),
    }
}
pub(crate) async fn google(
    config: &GoogleConfig,
    model: &str,
    report: &mut Report,
) -> Result<String> {
    match config.method {
        Some(AuthMethod::Antigravity) => {
            return subscription_login(report, opens_browser(false)).await;
        }
        Some(AuthMethod::GoogleAiPlan) => return plan_login(report, opens_browser(false)).await,
        Some(m @ (AuthMethod::ApiKey | AuthMethod::VertexExpress | AuthMethod::Gateway)) => {
            return Err(format!("Google {} is explicitly configured and does not use browser sign-in. Keep that configuration to use it, or explicitly run nanocode login antigravity (or /login antigravity) for subscription access; no billing route was changed.", m.name()).into());
        }
        _ => {}
    }
    let gcloud = std::env::var_os("PATH").and_then(|p| {
        std::env::split_paths(&p)
            .map(|d| d.join(GCLOUD))
            .find(|c| c.is_file())
    });
    match &gcloud {
        Some(path) => report.say(format!("gcloud: {}", path.display())),
        None => report.say("gcloud: not found on PATH"),
    }
    let sender = Client::native_sender()?;
    let auth = credentials(&sender, gcloud.as_deref(), report).await;
    report.release_codes();
    let auth = auth?;
    report.say(format!(
        "Credentials: {} from {}",
        auth.kind().name(),
        auth.origin()
    ));
    let location = config
        .location
        .clone()
        .or_else(|| lookup("GOOGLE_CLOUD_LOCATION"))
        .unwrap_or_else(|| VERTEX_GLOBAL_LOCATION.to_owned());
    let projects = Projects::new(auth.clone(), Arc::clone(&sender), &lookup);
    let store = Store::locate(config.state.clone(), &lookup);
    let preferred = auth.project_source(config.project.as_deref(), &lookup);
    let mut probed = Vec::new();
    if let Some((project, source)) = &preferred {
        report.say(format!(
            "Probing {project} (from {}) with {model} in {location} ...",
            source.name()
        ));
        let probe = projects.probe(project, &location, model).await;
        report.say(format!("  {project}: {}", probe.describe()));
        if probe.is_ready() {
            remember(&store, &auth, project, &location, model, report).await;
            return Ok(project.clone());
        }
        probed.push((
            Project {
                id: project.clone(),
                name: project.clone(),
            },
            probe,
        ));
    }
    report.say("Listing your active Google Cloud projects and probing each ...");
    let skip = preferred.as_ref().map(|(p, _)| p.as_str());
    let discovery = projects.discover(&location, model, skip).await?;
    probed.extend(discovery.probed);
    report.say(
        probed
            .iter()
            .map(|(p, pr)| format!("  {:<32} {}", p.id, pr.describe()))
            .collect::<Vec<_>>()
            .join("\n"),
    );
    if let Some(chosen) = discovery.chosen {
        report.say(format!("Picked {}.", chosen.id));
        remember(&store, &auth, &chosen.id, &location, model, report).await;
        return Ok(chosen.id);
    }
    let disabled: Vec<String> = probed
        .iter()
        .filter(|(_, p)| *p == Probe::Disabled)
        .map(|(p, _)| p.id.clone())
        .collect();
    if disabled.is_empty() {
        return Err(format!("No project you can reach has Vertex AI ready, and none only needs {VERTEX_SERVICE} enabled (see the list above: fix billing or permissions in one, or pass --google-project). {API_KEY_HELP}").into());
    }
    if matches!(report, Report::Notices { .. }) {
        return Err(format!("Vertex AI ({VERTEX_SERVICE}) is disabled in {}: enable it with gcloud services enable {VERTEX_SERVICE} --project PROJECT (Vertex AI calls bill to that project), or run nanocode setup google in a terminal to pick one, then /login vertex again. {API_KEY_HELP}", disabled.join(", ")).into());
    }
    eprintln!("Vertex AI ({VERTEX_SERVICE}) is disabled in:");
    for (i, p) in disabled.iter().enumerate() {
        eprintln!("  {}. {p}", i + 1);
    }
    let choice = ask(format!(
        "Enable it in which project? [1-{}, Enter to skip]",
        disabled.len()
    ))
    .await
    .and_then(|a| a.parse::<usize>().ok()?.checked_sub(1))
    .and_then(|i| disabled.get(i).cloned());
    let Some(project) = choice else {
        return Err(format!("Nothing enabled. Enable it yourself with: gcloud services enable {VERTEX_SERVICE} --project PROJECT, then rerun nanocode setup google. {API_KEY_HELP}").into());
    };
    let ok = ask(format!(
        "Enable {VERTEX_SERVICE} in {project}? Vertex AI calls will bill to {project}'s billing account. [y/N]"
    ))
    .await
    .is_some_and(|a| matches!(a.to_ascii_lowercase().as_str(), "y" | "yes"));
    if !ok {
        return Err(format!("Left {project} unchanged. {API_KEY_HELP}").into());
    }
    eprintln!("Enabling {VERTEX_SERVICE} in {project} ...");
    projects.enable(&project).await?;
    eprintln!(
        "Enabled. Waiting until 3 calls in a row succeed (Google can take a few minutes) ..."
    );
    let mut streak = 0;
    for attempt in 0..60 {
        if attempt > 0 {
            nanocode_platform::sleep(Duration::from_secs(5)).await;
        }
        match projects.call(&project, &location, model).await {
            Ok(()) => streak += 1,
            Err(e) => {
                streak = 0;
                eprintln!(
                    "  not ready yet: {}",
                    e.to_string().lines().next().unwrap_or_default()
                );
            }
        }
        if streak >= 3 {
            remember(&store, &auth, &project, &location, model, report).await;
            return Ok(project);
        }
    }
    Err(format!(
        "{VERTEX_SERVICE} is enabled in {project} but {model} still does not answer reliably; wait a few minutes and rerun nanocode setup google"
    )
    .into())
}
async fn check(config: &GoogleConfig, model: &str) -> Result<()> {
    let sender = Client::native_sender()?;
    let endpoint = Endpoint::discover(config, &lookup, Arc::clone(&sender), model).await?;
    let method = endpoint.route.method();
    println!("auth:     {}", method.name());
    if let Auth::Google(auth) = &endpoint.auth {
        println!("creds:    {} from {}", auth.kind().name(), auth.origin());
    }
    match &endpoint.route {
        Route::Vertex { project, location } => {
            println!("project:  {project}\nlocation: {location}")
        }
        Route::Antigravity { project } => {
            println!("project:  {project} (subscription-managed, not a Vertex billing project)")
        }
        Route::GoogleAiPlan => {
            println!("plan:     Google AI plan per-user quota (Interactions API)")
        }
        Route::GeminiApi | Route::Gateway | Route::VertexExpress => {}
    }
    println!("base:     {}\nmodel:    {model}", endpoint.base_url);
    if let Some(notice) = &endpoint.notice {
        println!("note:     {notice}");
    }
    let client = Client::new(endpoint, sender).with_retry(RetryPolicy::NONE);
    let started = nanocode_platform::now();
    let (op, res) = if matches!(method, AuthMethod::Antigravity | AuthMethod::GoogleAiPlan) {
        (
            "generateContent",
            client.generate(model, GENERATE_BODY).await.map(|_| ()),
        )
    } else {
        let path = client.endpoint().model_path(model, "countTokens");
        (
            "countTokens",
            client
                .json(Method::POST, &path, COUNT_TOKENS_BODY)
                .await
                .map(|_| ()),
        )
    };
    match res {
        Ok(()) => {
            println!("probe:    ok ({op} in {:?})", started.elapsed());
            Ok(())
        }
        Err(e) => {
            println!("probe:    failed");
            Err(e.to_string().into())
        }
    }
}
async fn subscription_login(report: &mut Report, open_browser: bool) -> Result<String> {
    report.say(SUBSCRIPTION_WARNING);
    let login = SubscriptionLogin::new(SUBSCRIPTION_REDIRECT_URI.to_owned())?;
    report.say(browse_if(
        "Antigravity subscription sign-in",
        &login.authorization_url()?,
        open_browser,
    ));
    let cb: Result<String> = match report {
        Report::Notices { codes, events } => {
            let Some((_, waiting)) = codes.as_mut() else {
                return Err("the subscription sign-in has no authorization code input channel".into());
            };
            drop(events.send(AppEvent::Notice(
                NoticeLevel::Info,
                "Finish signing in in the browser, then paste the authorization code or full callback URL with /login google CODE (or /login antigravity CODE).".to_owned(),
            )));
            nanocode_sync::select! {
                p = waiting.recv() => p.ok_or_else(|| "subscription sign-in authorization code input closed".into()),
                () = nanocode_platform::sleep(Duration::from_secs(300)) => Err("subscription sign-in timed out; run /login google again".into()),
            }
        }
        Report::Terminal => ask("Paste the authorization code or full callback URL:".to_owned())
            .await
            .filter(|v| !v.is_empty())
            .ok_or_else(|| "no subscription authorization code provided; run nanocode login google in a terminal or use /login google".into()),
    };
    report.release_codes();
    let creds = login.exchange(&cb?, Client::native_sender()?).await?;
    let project = creds.project.clone();
    SubscriptionStore::locate(None, &lookup)?
        .save(&creds)
        .await?;
    report.say("Saved Antigravity subscription credentials separately from Google Cloud Application Default Credentials.");
    Ok(project)
}
async fn plan_login(report: &mut Report, open_browser: bool) -> Result<String> {
    let client = PlanClient::from_env(&lookup)?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .map_err(|e| format!("could not listen for the Google sign-in callback: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("could not listen for the Google sign-in callback: {e}"))?
        .port();
    let origin = format!("http://127.0.0.1:{port}");
    let login = PlanLogin::new(client, format!("{origin}{PLAN_CALLBACK_PATH}"))?;
    report.say(browse_if(
        "the Google AI plan sign-in",
        &login.authorization_url()?,
        open_browser,
    ));
    let timeout = format!("the Google AI plan sign-in timed out; run {PLAN_LOGIN_COMMAND} again");
    let browser = async {
        plan_callback(&listener)
            .await
            .map(|(s, t)| (Some(s), format!("{origin}{t}")))
            .map_err(|e| format!("the Google sign-in callback failed: {e}"))
    };
    let received: Result<(Option<TcpStream>, String)> = match report {
        Report::Notices { codes, events } => {
            let Some((_, waiting)) = codes.as_mut() else {
                return Err("the Google AI plan sign-in has no callback input channel".into());
            };
            drop(
                events.send(AppEvent::Notice(
                    NoticeLevel::Info,
                    "Finish signing in in the browser. If it runs on another machine, paste the URL it ends on with /login google-ai-plan URL."
                        .to_owned(),
                )),
            );
            nanocode_sync::select! {
                r = browser => Ok(r?),
                p = waiting.recv() => p.map(|c| (None, c)).ok_or_else(|| "the Google AI plan sign-in input closed".into()),
                () = nanocode_platform::sleep(Duration::from_secs(600)) => Err(timeout.into()),
            }
        }
        Report::Terminal => nanocode_sync::select! {
            r = browser => Ok(r?),
            Some(p) = ask("Paste the URL the browser ended on after signing in:".to_owned()), if !open_browser => {
                (!p.is_empty()).then_some((None, p)).ok_or_else(|| "no callback URL provided; run nanocode login google-ai-plan in a terminal or use /login google-ai-plan".into())
            }
            () = nanocode_platform::sleep(Duration::from_secs(600)) => Err(timeout.into()),
        },
    };
    report.release_codes();
    let (stream, callback) = received?;
    let res = login.exchange(&callback, Client::native_sender()?).await;
    if let Some(mut stream) = stream {
        plan_reply(
            &mut stream,
            200,
            if res.is_ok() {
                SIGNED_IN_HTML
            } else {
                FAILED_HTML
            },
        )
        .await;
    }
    let creds = res?;
    PlanStore::locate(None, &lookup)?.save(&creds).await?;
    report.say("Saved the Google AI plan credentials separately from the Antigravity subscription and Google Cloud credentials.");
    Ok(creds.client.client_id)
}
async fn plan_callback(listener: &TcpListener) -> std::io::Result<(TcpStream, String)> {
    loop {
        let (mut stream, _) = listener.accept().await?;
        let (mut req, mut buf) = (Vec::new(), [0; 2048]);
        while !req.windows(4).any(|w| w == b"\r\n\r\n") && req.len() < 16 * 1024 {
            let n = stream.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            req.extend_from_slice(&buf[..n]);
        }
        let target = String::from_utf8_lossy(&req)
            .lines()
            .next()
            .and_then(|l| l.strip_prefix("GET ")?.split(' ').next())
            .unwrap_or_default()
            .to_owned();
        if target.split('?').next() == Some(PLAN_CALLBACK_PATH) {
            return Ok((stream, target));
        }
        plan_reply(&mut stream, 404, "").await;
    }
}
async fn plan_reply(stream: &mut TcpStream, status: u16, body: &str) {
    let reason = if status == 200 { "OK" } else { "Not Found" };
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    drop(stream.write_all(resp.as_bytes()).await);
    drop(stream.shutdown().await);
}
