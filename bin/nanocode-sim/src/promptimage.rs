use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use nanocode::{
    ClaudeClient, Nanocode, PromptRequest, Tools,
    backend::Prompt,
    claude::transport::{HttpError, HttpFuture, HttpRequest, HttpResponse, HttpTransport},
};
use nanocode_agent_core::input::UserInput;
use nanocode_sync::Atom;
use nanocode_sys::base64::STANDARD;
use nanocode_tool_host::{
    effects::EffectClass,
    image::{Image, Pixels, encode_png},
};
use serde_json::{Value, json};

use crate::{
    executor::{Clock, Ended},
    rng::Rng,
    steercarry::{CRASH_AFTER, epoch, event_stream},
};

const SESSION: &str = "0190f5a2-7c1e-7000-8000-0000007a4103";
const CLAUDE_MODEL: &str = "claude-opus-5-5";
const BASE_URL: &str = "http://model.sim/v1";
const LIMIT_BYTES: usize = 5 * 1024 * 1024;

struct Wire {
    hang: AtomicBool,
    calls: AtomicU64,
    bodies: Atom<Vec<String>>,
}

struct ClaudeWire(Arc<Wire>);

impl HttpTransport for ClaudeWire {
    fn post(&self, request: HttpRequest) -> HttpFuture<'_, Result<HttpResponse, HttpError>> {
        Box::pin(async move {
            let number = self.0.calls.fetch_add(1, Ordering::AcqRel) + 1;
            let body = request.body.clone();
            self.0.bodies.update(|bodies| bodies.push(body.clone()));
            drop(request);
            if self.0.hang.load(Ordering::Acquire) {
                nanocode_platform::sleep(CRASH_AFTER * 2).await;
            }
            let sse = crate::server::events(
                CLAUDE_MODEL,
                &format!("pi{number}"),
                &json!({"type": "text", "text": ""}),
                Some(json!({"type": "text_delta", "text": format!("reply {number}")})),
                "end_turn",
            );
            Ok(HttpResponse::new(
                nanocode_http::types::StatusCode::OK,
                event_stream(),
                Box::pin(nanocode_sync::stream::once(
                    async move { Ok(sse.into_bytes()) },
                )),
            ))
        })
    }
}

fn oversized(rng: &mut Rng) -> String {
    let side = 1400 + u32::try_from(rng.below(200)).expect("a small side");
    let mut pixels = Vec::new();
    while pixels.len() < side as usize * side as usize * 3 {
        pixels.extend_from_slice(&rng.range(0, u64::MAX - 1).to_le_bytes());
    }
    pixels.truncate(side as usize * side as usize * 3);
    let image = Image::new(side, side, Pixels::Rgb8(pixels)).expect("the pixels fill the image");
    let png = encode_png(&image);
    assert!(png.len() > LIMIT_BYTES, "noise does not compress");
    format!("data:image/png;base64,{}", STANDARD.encode(png))
}

struct NoEffects;

impl nanocode_gates::Tools for NoEffects {
    fn effect(&self, _tool: &str) -> EffectClass {
        EffectClass::External
    }
}

fn facts(gates: &Arc<nanocode_gatelog::MemoryGates>) -> Arc<nanocode_gates::GateFacts> {
    Arc::new(nanocode_gates::GateFacts::new(nanocode_gates::GateConfig {
        store: Arc::clone(gates) as nanocode_gates::SharedGates,
        policy: nanocode_gates::Policy {
            codec: nanocode_gatelog::Codec::Plain,
            at_risk: nanocode_gatelog::AtRisk { max: None },
            seen: nanocode_gates::Window::Turns(2),
            thinking: nanocode_gatelog::ThinkingRetention::Session,
        },
        extract: Arc::new(nanocode::claude::durability::ClaudeExtract::new(Vec::new())),
        tools: Arc::new(NoEffects),
        workspace: None,
    }))
}

fn runtime(
    wire: &Arc<Wire>,
    gates: &Arc<nanocode_gatelog::MemoryGates>,
) -> Result<Nanocode, String> {
    let client =
        ClaudeClient::messages_api(BASE_URL, "sk-sim", Duration::from_secs(10), CRASH_AFTER * 2)
            .map_err(|error| format!("claude client: {error}"))?
            .with_transport(ClaudeWire(Arc::clone(wire)));
    Nanocode::builder()
        .tools_factory(|_| Tools::builder().without_defaults().build())
        .runner_management(false)
        .workspace(std::env::temp_dir())
        .gates(facts(gates))
        .claude(nanocode::ClaudeHarness::new(client))
        .build()
        .map_err(|error| format!("runtime: {error}"))
}

async fn ask(agent: &nanocode::Agent, id: &str, prompt: Prompt) -> Result<String, String> {
    agent
        .prompt(PromptRequest::new(prompt).request_id(id))
        .await
        .map_err(|error| format!("{id} was refused: {error}"))?
        .result()
        .await
        .map(|reply| reply.final_message)
        .map_err(|error| format!("{id} failed: {error}"))
}

async fn run(
    wire: &Arc<Wire>,
    gates: &Arc<nanocode_gatelog::MemoryGates>,
    image: &str,
) -> Result<(), String> {
    let nanocode = runtime(wire, gates)?;
    let (agent, _events) = nanocode
        .spawn()
        .session_id(SESSION)
        .backend::<nanocode::Claude>()
        .model(nanocode::ClaudeModel::Opus55)
        .build()
        .await
        .map_err(|error| format!("open: {error}"))?;
    let shown = Prompt::content([
        UserInput::Text {
            text: "read the chart".to_owned(),
        },
        UserInput::Image {
            image_url: image.to_owned(),
            detail: None,
        },
    ]);
    let first = ask(&agent, "turn-image", shown).await?;
    let next = ask(&agent, "turn-continue", Prompt::new("continue")).await?;
    if (first.as_str(), next.as_str()) != ("reply 2", "reply 3") {
        return Err(format!("replies were {first:?} and {next:?}"));
    }
    Ok(())
}

fn check_request(body: &str) -> Result<(), String> {
    let request: Value =
        serde_json::from_str(body).map_err(|error| format!("invalid request: {error}"))?;
    let images: Vec<&str> = request["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|message| message["content"].as_array())
        .flatten()
        .filter(|block| block["type"] == "image")
        .filter_map(|block| block["source"]["data"].as_str())
        .collect();
    let [data] = images.as_slice() else {
        return Err(format!("a request carried {} images, not 1", images.len()));
    };
    let bytes = STANDARD
        .decode(data)
        .map_err(|_| "a request carried invalid image base64".to_owned())?;
    if bytes.is_empty() || bytes.len() > LIMIT_BYTES {
        return Err(format!("a request carried a {} byte image", bytes.len()));
    }
    Ok(())
}

pub fn check(seed: u64) -> Result<u64, String> {
    let clock = Clock::new();
    crate::host::enter(seed, &clock);
    let image = oversized(&mut Rng::derive(seed, "prompt_image"));
    let wire = Arc::new(Wire {
        hang: AtomicBool::new(true),
        calls: AtomicU64::new(0),
        bodies: Atom::new(Vec::new()),
    });
    let gates = Arc::new(nanocode_gatelog::MemoryGates::new());
    match epoch(seed, &clock, "prompt_image", run(&wire, &gates, &image)) {
        (Ended::Crashed, None) => {}
        (ended, result) => {
            return Err(format!(
                "prompt_image: ended {ended:?} with {result:?} before the crash"
            ));
        }
    }
    wire.hang.store(false, Ordering::Release);
    match epoch(
        seed,
        &clock,
        "prompt_image retry",
        run(&wire, &gates, &image),
    ) {
        (Ended::Finished, Some(Ok(()))) => {}
        (Ended::Finished, Some(Err(error))) => return Err(format!("prompt_image: {error}")),
        (ended, _) => return Err(format!("prompt_image: retry ended {ended:?}")),
    }
    let calls = wire.calls.load(Ordering::Acquire);
    if calls != 3 {
        return Err(format!("prompt_image: made {calls} model calls, not 3"));
    }
    wire.bodies
        .get()
        .iter()
        .try_for_each(|body| check_request(body))
        .map_err(|error| format!("prompt_image: {error}"))?;
    Ok(calls)
}
