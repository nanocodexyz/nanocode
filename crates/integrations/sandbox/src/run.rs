use crate::{
    bubblewrap::Bubblewrap,
    budget::{Admitted, Budget, Busy, Stopped},
    cgroup::{self, Usage},
    confine,
    egress::{Allowlist, Egress, Limits, Secret, Tls, tailnet_host},
};
use nanocode_executor::{JoinHandle, UnixStream, net::unix::Pipe, process::Command};
use nanocode_io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use nanocode_platform::timeout;
use nanocode_sync::{Signal, future::BoxFuture};
use std::{
    collections::VecDeque,
    io,
    iter::once,
    net::SocketAddr,
    os::fd::{OwnedFd, RawFd},
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};

pub enum Confinement {
    Bubblewrap {
        bwrap: PathBuf,
        launcher: PathBuf,
        root: PathBuf,
        work: PathBuf,
    },
    Landlock {
        launcher: PathBuf,
    },
}

#[derive(Clone, Copy, Debug)]
pub struct Caps {
    pub output: usize,
    pub errors: usize,
    pub header: usize,
    pub body: usize,
}

pub struct Reach {
    pub tls: Arc<Tls>,
    pub tailnet: Option<SocketAddr>,
    pub limits: Limits,
}

pub struct Runner {
    confinement: Confinement,
    scratch: PathBuf,
    sockets: PathBuf,
    reach: Reach,
    caps: Caps,
    budget: Budget,
    cgroups: Option<Cgroups>,
}

pub struct Cgroups {
    pub tree: cgroup::Tree,
    pub limits: cgroup::Limits,
    pub settle: Duration,
}

impl Drop for Runner {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.sockets).ok();
    }
}

#[derive(Clone, Copy)]
pub struct Read<'a> {
    pub path: &'a Path,
    pub name: &'a str,
}

pub struct Call<'a> {
    pub program: Read<'a>,
    pub reads: &'a [Read<'a>],
    pub input: Option<&'a str>,
    pub within: Duration,
    pub admitted: Option<&'a Admitted<'a>>,
    pub hosts: &'a [String],
    pub private_hosts: &'a [String],
    pub tailnet: bool,
    pub refusal: fn(&str) -> String,
    pub secrets: Vec<Secret>,
    pub host: Option<Arc<dyn Host>>,
}

pub enum Seen<'a> {
    Mounted {
        root: &'a Path,
        work: &'a Path,
        proxy: PathBuf,
        host: Option<RawFd>,
    },
    InPlace {
        work: &'a Path,
        port: u16,
        host: Option<RawFd>,
    },
}

impl Seen<'_> {
    #[must_use]
    pub fn read(&self, read: Read<'_>) -> PathBuf {
        match self {
            Self::Mounted { root, .. } => root.join(read.name),
            Self::InPlace { .. } => read.path.into(),
        }
    }
}

pub enum Ran {
    Exited {
        output: Vec<u8>,
        errors: Vec<u8>,
        denied: Vec<String>,
        unreachable: Vec<String>,
    },
    TimedOut,
    Overflowed,
    Stopped(Stopped),
}

pub struct Reply {
    pub header: Vec<u8>,
    pub parts: Vec<Arc<[u8]>>,
}

pub trait Host: Send + Sync {
    fn answer(&self, header: Vec<u8>, body: Vec<u8>) -> BoxFuture<'_, io::Result<Reply>>;
    fn busy(&self, busy: Busy) -> Vec<u8>;
    fn failed(&self, failure: io::Error);
}

impl Runner {
    pub fn new(
        confinement: Confinement,
        scratch: PathBuf,
        sockets: PathBuf,
        reach: Reach,
        caps: Caps,
        budget: Budget,
    ) -> io::Result<Self> {
        std::fs::create_dir(&sockets)?;
        Ok(Self {
            confinement,
            scratch,
            sockets,
            reach,
            caps,
            budget,
            cgroups: None,
        })
    }

    #[must_use]
    pub fn with_cgroups(mut self, cgroups: Cgroups) -> Self {
        self.cgroups = Some(cgroups);
        self
    }

    #[must_use]
    pub const fn cgroups(&self) -> Option<&Cgroups> {
        self.cgroups.as_ref()
    }

    #[must_use]
    pub const fn budget(&self) -> &Budget {
        &self.budget
    }

    pub async fn run(
        &self,
        call: Call<'_>,
        compose: impl FnOnce(&Seen<'_>, &mut Command),
    ) -> io::Result<Ran> {
        self.run_measured(call, compose).await.map(|(ran, _)| ran)
    }

    pub async fn run_measured(
        &self,
        call: Call<'_>,
        compose: impl FnOnce(&Seen<'_>, &mut Command),
    ) -> io::Result<(Ran, Option<Usage>)> {
        let Some(cgroups) = &self.cgroups else {
            return Ok((self.run_in(call, compose, None).await?, None));
        };
        let name = nanocode_platform::uuid_v4().simple().to_string();
        let group = cgroups.tree.create(&name, &cgroups.limits)?;
        let ran = self.run_in(call, compose, Some(group.procs())).await;
        let usage = group.kill().and_then(|()| group.usage());
        let removed = group.remove(cgroups.settle).await;
        let (ran, usage) = (ran?, usage?);
        removed?;
        Ok((ran, Some(usage)))
    }

    async fn run_in(
        &self,
        call: Call<'_>,
        compose: impl FnOnce(&Seen<'_>, &mut Command),
        procs: Option<&Path>,
    ) -> io::Result<Ran> {
        let id = nanocode_platform::uuid_v4().simple().to_string();
        let mut cleanup = Cleanup {
            work: self.scratch.join(&id),
            group: None,
        };
        std::fs::create_dir_all(&cleanup.work)?;
        let socket = self.sockets.join(format!("{}.sock", &id[..16]));
        let channel = match call.host {
            Some(host) => {
                let confine::Channel {
                    host: stream,
                    program,
                    input,
                } = confine::channel()?;
                stream.set_nonblocking(true)?;
                let input = Pipe::from_owned_fd(OwnedFd::from(input))?;
                Some((UnixStream::from_std(stream)?, host, program, input))
            }
            None => None,
        };
        let host = channel.as_ref().map(|_| confine::CHANNEL_DESCRIPTOR);
        let allowlist = Allowlist {
            hosts: call
                .hosts
                .iter()
                .filter(|h| call.tailnet || !tailnet_host(h))
                .cloned()
                .collect(),
            private_hosts: call.private_hosts.to_vec(),
            secrets: call.secrets,
            tls: Arc::clone(&self.reach.tls),
            tailnet: self.reach.tailnet.filter(|_| call.tailnet),
            refusal: call.refusal,
            limits: self.reach.limits,
        };
        let egress = match self.confinement {
            Confinement::Bubblewrap { .. } => Egress::unix(&socket, allowlist)?,
            Confinement::Landlock { .. } => Egress::tcp(allowlist).await?,
        };
        let reads = || once(call.program).chain(call.reads.iter().copied());
        let mut command = match &self.confinement {
            Confinement::Bubblewrap {
                bwrap,
                launcher,
                root,
                work,
            } => {
                let mut sb = Bubblewrap::new(bwrap, &cleanup.work, work);
                for Read { path, name } in reads() {
                    sb.read(path, &root.join(name));
                }
                let proxy = root.join("proxy.sock");
                sb.bind(&socket, &proxy);
                let prog = root.join(call.program.name);
                let mut child = match (host, procs) {
                    (None, None) => sb.command(prog),
                    _ => sb.command_joined(launcher, procs, host.is_some(), prog),
                };
                compose(
                    &Seen::Mounted {
                        root,
                        work,
                        proxy,
                        host,
                    },
                    &mut child,
                );
                child
            }
            Confinement::Landlock { launcher } => {
                let port = egress.port();
                let policy = confine::Policy {
                    read: reads().map(|r| r.path.into()).collect(),
                    write: cleanup.work.clone(),
                    port,
                };
                let mut child =
                    policy.command_joined(launcher, procs, host.is_some(), call.program.path)?;
                compose(
                    &Seen::InPlace {
                        work: &cleanup.work,
                        port,
                        host,
                    },
                    &mut child,
                );
                child
            }
        };
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let (channel, input) = match channel {
            Some((stream, host, program, input)) => {
                command.stdin(Stdio::from(program));
                (Some((stream, host)), Some(input))
            }
            None => {
                command.stdin(Stdio::piped());
                (None, None)
            }
        };
        let mut child = command.spawn()?;
        drop(command);
        if let Confinement::Landlock { .. } = self.confinement {
            cleanup.group = child
                .id()
                .and_then(|id| i32::try_from(id).ok())
                .filter(|&id| id != 0);
        }
        let mut stdin: Box<dyn AsyncWrite + Send + Unpin> = match input {
            Some(input) => Box::new(input),
            None => Box::new(
                child
                    .stdin
                    .take()
                    .ok_or_else(|| io::Error::other("no stdin"))?,
            ),
        };
        let overflow = Arc::new(Signal::new());
        let output = read_all(child.stdout.take(), self.caps.output, Arc::clone(&overflow));
        let errors = read_tail(child.stderr.take(), self.caps.errors);
        let watch = self.budget.watch(child.id(), call.admitted);
        let exchanged = async {
            let run = async {
                let wrote = match call.input {
                    Some(input) => stdin.write_all(input.as_bytes()).await,
                    None => Ok(()),
                };
                drop(stdin);
                let exited = timeout(call.within, async {
                    nanocode_sync::select! {
                        status = child.wait() => Some(status),
                        () = overflow.wait() => None,
                    }
                })
                .await;
                (wrote, exited)
            };
            nanocode_sync::select! {
                ran = run => Ok(ran),
                stop = watch => Err(stop),
            }
        };
        let ran = match channel {
            None => exchanged.await,
            Some((stream, host)) => {
                let (base, mut held) = (call.admitted.map_or(0, Admitted::expected), Vec::new());
                let serving = serve(stream, host.as_ref(), self.caps, |b| {
                    self.budget.charge(&mut held, base, b)
                });
                let (mut exchanged, mut serving, mut served) =
                    (std::pin::pin!(exchanged), std::pin::pin!(serving), false);
                loop {
                    nanocode_sync::select! {
                        ran = &mut exchanged => break ran,
                        failure = &mut serving, if !served => {
                            served = true;
                            if let Err(failure) = failure {
                                host.failed(failure);
                            }
                        }
                    }
                }
            }
        };
        cleanup.kill();
        let (wrote, exited) = match ran {
            Ok(ran) => ran,
            Err(stopped) => return Ok(Ran::Stopped(stopped)),
        };
        wrote?;
        let Ok(exited) = exited else {
            return Ok(Ran::TimedOut);
        };
        let Some(exited) = exited else {
            child.start_kill().ok();
            return Ok(Ran::Overflowed);
        };
        exited?;
        let (output, errors) = (output.await??, errors.await??);
        drop(cleanup);
        Ok(match output {
            Some(output) => Ran::Exited {
                output,
                errors,
                denied: egress.denied(),
                unreachable: egress.unreachable(),
            },
            None => Ran::Overflowed,
        })
    }
}

struct Cleanup {
    work: PathBuf,
    group: Option<i32>,
}

impl Cleanup {
    fn kill(&mut self) {
        if let Some(g) = self.group.take() {
            nanocode_platform::unix::signal_group(g, nanocode_sys::libc::SIGKILL).ok();
        }
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        self.kill();
        std::fs::remove_dir_all(&self.work).ok();
    }
}

async fn serve(
    mut stream: UnixStream,
    host: &dyn Host,
    caps: Caps,
    mut charge: impl FnMut(usize) -> Result<(), Busy>,
) -> io::Result<()> {
    let prefix =
        |n: usize| Ok::<_, io::Error>(u32::try_from(n).map_err(io::Error::other)?.to_be_bytes());
    while let Some(header) = frame(&mut stream, caps.header).await? {
        let body = frame(&mut stream, caps.body)
            .await?
            .ok_or_else(|| io::Error::other("a frame without its body"))?;
        let Reply { header, parts } = host.answer(header, body).await?;
        let len: usize = parts.iter().map(|p| p.len()).sum();
        let (header, parts, len) = match len {
            0 => (header, parts, 0),
            n => match charge(n) {
                Ok(()) => (header, parts, n),
                Err(busy) => (host.busy(busy), Vec::new(), 0),
            },
        };
        stream.write_all(&prefix(header.len())?).await?;
        stream.write_all(&header).await?;
        stream.write_all(&prefix(len)?).await?;
        for part in &parts {
            stream.write_all(part).await?;
        }
    }
    Ok(())
}

async fn frame(stream: &mut UnixStream, limit: usize) -> io::Result<Option<Vec<u8>>> {
    let mut len = [0; 4];
    match stream.read_exact(&mut len).await {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = usize::try_from(u32::from_be_bytes(len)).map_err(io::Error::other)?;
    if len > limit {
        return Err(io::Error::other(format!("a host frame of {len} bytes")));
    }
    let mut part = vec![0; len];
    stream.read_exact(&mut part).await?;
    Ok(Some(part))
}

fn read_tail<R: AsyncRead + Unpin + Send + 'static>(
    pipe: Option<R>,
    most: usize,
) -> JoinHandle<io::Result<Vec<u8>>> {
    nanocode_platform::spawn_task(async move {
        let mut pipe = pipe.ok_or_else(|| io::Error::other("no pipe"))?;
        let (mut tail, mut chunk) = (VecDeque::new(), vec![0; 64 * 1024]);
        loop {
            let n = pipe.read(&mut chunk).await?;
            if n == 0 {
                break;
            }
            tail.extend(&chunk[..n]);
            tail.drain(..tail.len().saturating_sub(most));
        }
        Ok(tail.into())
    })
}

fn read_all<R: AsyncRead + Unpin + Send + 'static>(
    pipe: Option<R>,
    most: usize,
    overflow: Arc<Signal>,
) -> JoinHandle<io::Result<Option<Vec<u8>>>> {
    nanocode_platform::spawn_task(async move {
        let mut pipe = pipe.ok_or_else(|| io::Error::other("no pipe"))?;
        let limit = u64::try_from(most)
            .map_err(io::Error::other)?
            .saturating_add(1);
        let mut bytes = Vec::new();
        pipe.take(limit).read_to_end(&mut bytes).await?;
        if bytes.len() > most {
            overflow.fire();
            return Ok(None);
        }
        Ok(Some(bytes))
    })
}
