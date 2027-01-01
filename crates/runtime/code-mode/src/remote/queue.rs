use std::{
    collections::{HashMap, HashSet},
    future::Future,
    pin::pin,
    sync::Arc,
    time::Duration,
};

use nanocode_platform::Instant;
use nanocode_sync::{
    FutureExt, Stream, StreamExt,
    future::{BoxFuture, Either},
    mpsc,
    stream::FuturesUnordered,
};
use serde_json::Value;

use super::{
    NOT_RECEIVED, RemoteClient, RemoteContext, RemoteLink, RemoteOperation, RemoteTransport,
    output_from_wire,
};
use crate::embedded::CodeModeHostError;

const DERIVED_REQUESTS: u64 = 1 << 52;

#[must_use]
pub fn request_id(call_id: &str) -> u64 {
    let hash = call_id.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    });
    DERIVED_REQUESTS | ((hash ^ (hash >> 52)) & (DERIVED_REQUESTS - 1))
}

pub struct QueuedCall<O> {
    pub name: String,
    pub input: Arc<Value>,
    pub context: RemoteContext,
    pub request: Option<u64>,
    pub origin: O,
}

impl<O> QueuedCall<O> {
    #[must_use]
    pub fn request_id(&self) -> u64 {
        self.request
            .unwrap_or_else(|| request_id(&self.context.call_id))
    }
}

pub struct Polled<O> {
    pub calls: Vec<QueuedCall<O>>,
    pub stop: Vec<(String, String)>,
    pub cancel: Vec<(String, String)>,
    pub watch: Vec<(String, String)>,
}

impl<O> Default for Polled<O> {
    fn default() -> Self {
        Self {
            calls: Vec::new(),
            stop: Vec::new(),
            cancel: Vec::new(),
            watch: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Admit {
    Send,
    Wait,
    Refuse(String),
}

pub enum Settlement {
    Completed(Value),
    Unavailable(String),
    Unknown,
}

impl Settlement {
    #[must_use]
    pub fn outcome(&self) -> Option<Value> {
        match self {
            Self::Completed(output) => {
                Some(serde_json::json!({"status": "completed", "output": output}))
            }
            Self::Unavailable(message) => {
                Some(serde_json::json!({"status": "unavailable", "message": message}))
            }
            Self::Unknown => None,
        }
    }
}

pub trait CommandQueue: Send + Sync + 'static {
    type Origin: Clone + Send + Sync + 'static;
    type Error: std::fmt::Display + Send + 'static;

    fn poll(&self) -> impl Future<Output = Result<Polled<Self::Origin>, Self::Error>> + Send;
    fn admit(
        &self,
        calls: &[QueuedCall<Self::Origin>],
    ) -> impl Future<Output = Result<Vec<Admit>, Self::Error>> + Send {
        std::future::ready(Ok(vec![Admit::Send; calls.len()]))
    }
    fn settle(
        &self,
        settled: &[(String, Settlement)],
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;
    fn turns_ended(&self, turns: &[(String, String)]) -> impl Future<Output = Vec<bool>> + Send;
    fn unsettled(&self, commands: &[String], error: &str);
    fn next_deadline(&self) -> Option<Instant> {
        None
    }
    fn end_due(&self) -> bool {
        false
    }
}

#[derive(Clone, Copy)]
pub struct QueueOptions {
    pub operation_timeout: Option<Duration>,
    pub poll: Duration,
    pub busy_poll: Duration,
    pub end_check: Duration,
    pub cancels_calls: bool,
}

type Replied = BoxFuture<'static, (String, u64, bool, Result<Option<Value>, CodeModeHostError>)>;

enum Released {
    Settled(Vec<String>),
    Retry(Vec<String>),
    Refused(Vec<String>),
}

enum Done {
    Reply {
        command: String,
        request: u64,
        resumed: bool,
        stopped: Option<String>,
        result: Result<Option<Value>, CodeModeHostError>,
    },
    Refused {
        command: String,
        reason: String,
    },
}

pub async fn serve_queue<Q: CommandQueue>(
    link: impl RemoteLink,
    queue: Arc<Q>,
    wakeups: impl Stream<Item = ()> + Send,
    options: QueueOptions,
    failed: impl Future<Output = Q::Error>,
) -> Result<String, Q::Error> {
    let first = queue.poll().await?;
    let mut flights: HashMap<String, String> = HashMap::new();
    let mut stopped: HashMap<String, String> = HashMap::new();
    let pending = first.calls.iter().map(QueuedCall::request_id).collect();
    let (client, driver, resumed) =
        RemoteClient::resuming(link, options.operation_timeout, pending);
    let mut driver = nanocode_platform::spawn_task(driver);
    let mut replies: FuturesUnordered<Replied> = FuturesUnordered::new();
    for (call, (request, reply)) in first.calls.iter().zip(resumed) {
        let command = call.context.call_id.clone();
        flights.insert(command.clone(), call.context.session_id.clone());
        replies.push(Box::pin(
            reply.map(move |result| (command, request, true, result)),
        ));
    }
    let (done, settling) = mpsc::unbounded_channel();
    let (release, mut released) = mpsc::unbounded_channel();
    nanocode_platform::spawn_task(settle(
        Arc::clone(&queue),
        client.clone(),
        settling,
        release,
    ));
    let mut failed = pin!(failed);
    let mut wakeups = pin!(wakeups);
    let mut awake = true;
    let mut watching = HashSet::new();
    let mut cancelled = HashSet::new();
    let mut checked = nanocode_platform::now();
    let mut polled = Some(first);
    let mut next = nanocode_platform::now();
    let mut due = false;
    let result = loop {
        if let Some(polled) = polled.take() {
            let calls = polled.calls.len();
            watching.extend(polled.watch);
            for (session_id, turn_id) in polled.cancel {
                if cancelled.insert((session_id.clone(), turn_id.clone())) {
                    notify(
                        &client,
                        RemoteOperation::CancelTurn {
                            session_id,
                            turn_id: Some(turn_id),
                        },
                    );
                }
            }
            for (command, reason) in polled.stop {
                if stopped.contains_key(&command) {
                    continue;
                }
                stopped.insert(command.clone(), reason.clone());
                match flights.get(&command) {
                    Some(session_id) if options.cancels_calls => notify(
                        &client,
                        RemoteOperation::CancelCall {
                            session_id: session_id.clone(),
                            call_id: command,
                        },
                    ),
                    Some(_) => {}
                    None => {
                        flights.insert(command.clone(), String::new());
                        let _ = done.send(Done::Refused { command, reason });
                    }
                }
            }
            let fresh: Vec<_> = polled
                .calls
                .into_iter()
                .filter(|c| {
                    let id = &c.context.call_id;
                    !flights.contains_key(id) && !stopped.contains_key(id)
                })
                .collect();
            if !fresh.is_empty() {
                let admitted = match queue.admit(&fresh).await {
                    Ok(admitted) => admitted,
                    Err(error) => break Err(error),
                };
                let (mut operations, mut sent) = (Vec::new(), Vec::new());
                for (index, call) in fresh.into_iter().enumerate() {
                    let command = call.context.call_id.clone();
                    match admitted.get(index).cloned().unwrap_or(Admit::Wait) {
                        Admit::Send => {
                            let request = call.request_id();
                            flights.insert(command.clone(), call.context.session_id.clone());
                            sent.push((command, request));
                            operations.push((
                                request,
                                RemoteOperation::Call {
                                    name: call.name,
                                    input: Arc::unwrap_or_clone(call.input),
                                    selected_tools: None,
                                    run_time_ms: None,
                                    context: call.context,
                                },
                            ));
                        }
                        Admit::Wait => {}
                        Admit::Refuse(reason) => {
                            flights.insert(command.clone(), String::new());
                            let _ = done.send(Done::Refused { command, reason });
                        }
                    }
                }
                for ((command, request), reply) in sent.into_iter().zip(client.calls(operations)) {
                    replies.push(Box::pin(
                        reply.map(move |result| (command, request, false, result.map(Some))),
                    ));
                }
            }
            if !watching.is_empty() && (queue.end_due() || checked.elapsed() >= options.end_check) {
                let turns: Vec<_> = watching.iter().cloned().collect();
                for ((session_id, turn_id), ended) in turns
                    .clone()
                    .into_iter()
                    .zip(queue.turns_ended(&turns).await)
                {
                    if ended {
                        watching.remove(&(session_id.clone(), turn_id.clone()));
                        notify(
                            &client,
                            RemoteOperation::EndTurn {
                                session_id,
                                turn_id,
                                hook_event_name: "Stop".into(),
                            },
                        );
                    }
                }
                checked = nanocode_platform::now();
            }
            let now = nanocode_platform::now();
            next = if calls > 0 || !flights.is_empty() || !watching.is_empty() {
                let polled = now + options.busy_poll;
                queue
                    .next_deadline()
                    .map_or(polled, |d| d.clamp(now, polled))
            } else {
                now + options.poll
            };
        }
        if std::mem::take(&mut due) {
            match queue.poll().await {
                Ok(next) => {
                    polled = Some(next);
                    continue;
                }
                Err(error) => break Err(error),
            }
        }
        let wakeup = if awake {
            Either::Left(wakeups.next())
        } else {
            Either::Right(std::future::pending())
        };
        nanocode_sync::select! {
            reason = &mut driver => break Ok(reason.unwrap_or_else(|e| e.to_string())),
            error = &mut failed => break Err(error),
            woken = wakeup => match woken {
                Some(()) => due = true,
                None => awake = false,
            },
            Some(release) = released.recv() => {
                let commands = match release {
                    Released::Retry(c) => { due = true; c }
                    Released::Settled(c) | Released::Refused(c) => c,
                };
                for command in commands {
                    flights.remove(&command);
                    stopped.remove(&command);
                }
            },
            Some((command, request, resumed, result)) = replies.next(), if !replies.is_empty() => {
                let stopped = stopped.get(&command).cloned();
                let _ = done.send(Done::Reply { command, request, resumed, stopped, result });
            },
            () = nanocode_platform::sleep_until(next) => match queue.poll().await {
                Ok(next) => polled = Some(next),
                Err(error) => break Err(error),
            },
        }
    };
    driver.abort();
    result
}

fn notify(client: &RemoteClient, operation: RemoteOperation) {
    let client = client.clone();
    nanocode_platform::spawn_task(async move {
        drop(client.request(operation, Vec::new(), None).await);
    });
}

async fn settle<Q: CommandQueue>(
    queue: Arc<Q>,
    client: RemoteClient,
    mut done: mpsc::UnboundedReceiver<Done>,
    release: mpsc::UnboundedSender<Released>,
) {
    while let Some(first) = done.recv().await {
        let mut batch = vec![first];
        while let Ok(more) = done.try_recv() {
            batch.push(more);
        }
        let (mut settled, mut acks, mut released, mut refused, mut finished) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
        for item in batch {
            match item {
                Done::Refused { command, reason } => {
                    settled.push((command, Settlement::Unavailable(reason)));
                }
                Done::Reply {
                    command,
                    request,
                    resumed,
                    stopped,
                    result,
                } => match result {
                    Ok(Some(value)) => {
                        acks.push(request);
                        let completed = output_from_wire(value)
                            .and_then(|o| {
                                o.into_wire()
                                    .map_err(|e| CodeModeHostError::new(e.to_string()))
                            })
                            .and_then(|w| {
                                serde_json::to_value(w)
                                    .map_err(|e| CodeModeHostError::new(e.to_string()))
                            });
                        settled.push((
                            command,
                            completed.map_or(Settlement::Unknown, Settlement::Completed),
                        ));
                    }
                    Ok(None) => {
                        acks.push(request);
                        settled.push((command, Settlement::Unknown));
                    }
                    Err(_) if client.failure().is_some() => released.push(command),
                    Err(e) if e.message() == NOT_RECEIVED => match stopped {
                        Some(reason) => settled.push((command, Settlement::Unavailable(reason))),
                        None if resumed => released.push(command),
                        None => refused.push(command),
                    },
                    Err(e) if e.is_unsent() => {
                        settled.push((command, Settlement::Unavailable(e.to_string())));
                    }
                    Err(_) => {
                        acks.push(request);
                        settled.push((command, Settlement::Unknown));
                    }
                },
            }
        }
        if !settled.is_empty() {
            let commands: Vec<_> = settled.iter().map(|(c, _)| c.clone()).collect();
            match queue.settle(&settled).await {
                Ok(()) => {
                    if !acks.is_empty() {
                        drop(client.ack(acks));
                    }
                    finished = commands;
                }
                Err(error) => {
                    queue.unsettled(&commands, &format!("{error:#}"));
                    released.extend(commands);
                }
            }
        }
        for (items, msg) in [
            (finished, Released::Settled as fn(Vec<String>) -> Released),
            (refused, Released::Refused),
            (released, Released::Retry),
        ] {
            if !items.is_empty() {
                let _ = release.send(msg(items));
            }
        }
    }
}
