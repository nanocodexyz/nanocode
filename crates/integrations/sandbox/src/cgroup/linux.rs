use super::{Controllers, Limits, Memory, Pids, Reason, Refused, Unavailable, Usage};
use nanocode_platform::sleep;
use nanocode_sys::libc::{EACCES, EBUSY, EPERM, EROFS};
use std::{
    fs,
    io::{self, ErrorKind},
    path::{Component, Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

const ROOT: &str = "/sys/fs/cgroup";
const PROBE: &str = "probe-";

pub struct Tree {
    base: PathBuf,
    controllers: Controllers,
    stranded: Arc<AtomicU64>,
}

pub struct Group {
    path: PathBuf,
    procs: PathBuf,
    controllers: Controllers,
    removed: bool,
    stranded: Arc<AtomicU64>,
}

pub fn detect() -> Result<Tree, Unavailable> {
    let root = Path::new(ROOT);
    if !root.join("cgroup.controllers").is_file() {
        return Err(Unavailable::NotUnified);
    }
    let own = root.join(own_cgroup().ok_or(Unavailable::NotUnified)?);
    let mut candidates = vec![own.clone()];
    if own != root {
        candidates.extend(own.parent().map(Path::to_path_buf));
    }
    assert!(candidates.len() <= 2);
    let mut refused = Vec::with_capacity(candidates.len());
    for base in candidates {
        match claim(&base) {
            Ok(controllers) => {
                return Ok(Tree {
                    base,
                    controllers,
                    stranded: Arc::new(AtomicU64::new(0)),
                });
            }
            Err(reason) => refused.push(Refused { path: base, reason }),
        }
    }
    Err(Unavailable::Refused(refused))
}

pub fn join(procs: &Path) -> io::Result<()> {
    fs::write(procs, std::process::id().to_string()).map_err(|e| ctx(e, "joining", procs))
}

fn own_cgroup() -> Option<PathBuf> {
    let text = fs::read_to_string("/proc/self/cgroup").ok()?;
    let path = Path::new(text.lines().find_map(|l| l.strip_prefix("0::"))?);
    path.components()
        .all(|p| matches!(p, Component::RootDir | Component::Normal(_)))
        .then(|| path.strip_prefix("/").unwrap_or(path).to_path_buf())
}

fn read_controllers(path: PathBuf) -> Result<Controllers, Reason> {
    let text = fs::read_to_string(path).map_err(|_| Reason::Unreadable)?;
    let mut c = Controllers::default();
    for name in text.split_whitespace() {
        match name {
            "cpu" => c.cpu = true,
            "memory" => c.memory = true,
            "pids" => c.pids = true,
            "io" => c.io = true,
            _ => {}
        }
    }
    Ok(c)
}

fn claim(base: &Path) -> Result<Controllers, Reason> {
    let avail = read_controllers(base.join("cgroup.controllers"))?;
    if avail == Controllers::default() {
        return Err(Reason::NoControllers);
    }
    let enabled = read_controllers(base.join("cgroup.subtree_control"))?;
    let probe = base.join(format!("{PROBE}{}", nanocode_platform::uuid_v4().simple()));
    let refuse = |e: io::Error| match e.raw_os_error() {
        Some(EBUSY) => Reason::InternalProcesses,
        Some(EACCES | EPERM | EROFS) => Reason::NotWritable,
        _ => Reason::Unreadable,
    };
    fs::create_dir(&probe).map_err(refuse)?;
    fs::remove_dir(&probe).map_err(refuse)?;
    let change: Vec<&str> = [
        (avail.cpu && !enabled.cpu, "+cpu"),
        (avail.memory && !enabled.memory, "+memory"),
        (avail.pids && !enabled.pids, "+pids"),
        (avail.io && !enabled.io, "+io"),
    ]
    .into_iter()
    .filter_map(|(w, t)| w.then_some(t))
    .collect();
    if !change.is_empty() {
        fs::write(base.join("cgroup.subtree_control"), change.join(" ")).map_err(refuse)?;
    }
    let enabled = read_controllers(base.join("cgroup.subtree_control"))?;
    (enabled != Controllers::default())
        .then_some(enabled)
        .ok_or(Reason::NoControllers)
}

fn ctx(e: io::Error, doing: &str, path: &Path) -> io::Error {
    io::Error::new(e.kind(), format!("{doing} {}: {e}", path.display()))
}

fn malformed(path: &Path, line: &str) -> io::Error {
    io::Error::new(
        ErrorKind::InvalidData,
        format!("{} has a malformed line: {line}", path.display()),
    )
}

impl Tree {
    #[must_use]
    pub fn base(&self) -> &Path {
        &self.base
    }

    #[must_use]
    pub const fn controllers(&self) -> Controllers {
        self.controllers
    }

    #[must_use]
    pub fn stranded(&self) -> u64 {
        self.stranded.load(Ordering::Relaxed)
    }

    pub fn create(&self, name: &str, limits: &Limits) -> io::Result<Group> {
        assert!(!name.is_empty() && !name.contains('/') && !name.starts_with(PROBE));
        let mut writes = Vec::with_capacity(6);
        let c = self.controllers;
        let mut add = |has, ctrl, file, val| -> io::Result<()> {
            if !has {
                return Err(io::Error::new(
                    ErrorKind::Unsupported,
                    format!(
                        "the cgroup subtree at {} does not delegate the {ctrl} controller",
                        self.base.display()
                    ),
                ));
            }
            writes.push((file, val));
            Ok(())
        };
        if let Some(cpu) = limits.cpu {
            add(
                c.cpu,
                "cpu",
                "cpu.max",
                format!("{} {}", cpu.quota.as_micros(), cpu.period.as_micros()),
            )?;
        }
        for (file, bytes) in [
            ("memory.high", limits.memory_high),
            ("memory.max", limits.memory_max),
            ("memory.swap.max", limits.swap_max),
        ] {
            if let Some(b) = bytes {
                add(c.memory, "memory", file, b.to_string())?;
            }
        }
        if let Some(pids) = limits.pids_max {
            add(c.pids, "pids", "pids.max", pids.to_string())?;
        }
        if let Some(w) = limits.io_weight {
            add(c.io, "io", "io.weight", format!("default {w}"))?;
        }
        assert!(writes.len() <= 6);
        let path = self.base.join(name);
        fs::create_dir(&path).map_err(|e| ctx(e, "creating", &path))?;
        let group = Group {
            procs: path.join("cgroup.procs"),
            path,
            controllers: c,
            removed: false,
            stranded: Arc::clone(&self.stranded),
        };
        for (file, val) in writes {
            let p = group.path.join(file);
            fs::write(&p, &val).map_err(|e| ctx(e, &format!("writing {val} to"), &p))?;
        }
        Ok(group)
    }
}

impl Group {
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    #[must_use]
    pub fn procs(&self) -> &Path {
        &self.procs
    }

    pub fn kill(&self) -> io::Result<()> {
        assert!(!self.removed);
        let file = self.path.join("cgroup.kill");
        fs::write(&file, "1").map_err(|e| ctx(e, "writing 1 to", &file))
    }

    pub fn usage(&self) -> io::Result<Usage> {
        assert!(!self.removed);
        let cpu = self.keyed("cpu.stat")?;
        let micros = |k| val(&cpu, k, "cpu.stat").map(Duration::from_micros);
        let memory = if self.controllers.memory {
            let ev = self.keyed("memory.events")?;
            let get = |k| val(&ev, k, "memory.events");
            Some(Memory {
                peak: self.single("memory.peak")?,
                high: get("high")?,
                max: get("max")?,
                oom: get("oom")?,
                oom_kill: get("oom_kill")?,
            })
        } else {
            None
        };
        let pids = if self.controllers.pids {
            let ev = self.keyed("pids.events")?;
            Some(Pids {
                peak: self.single("pids.peak")?,
                max: val(&ev, "max", "pids.events")?,
            })
        } else {
            None
        };
        let throttled = if self.controllers.cpu {
            Some(micros("throttled_usec")?)
        } else {
            None
        };
        Ok(Usage {
            cpu: micros("usage_usec")?,
            throttled,
            memory,
            pids,
        })
    }

    pub async fn remove(mut self, settle: Duration) -> io::Result<()> {
        assert!(!self.removed);
        let began = Instant::now();
        loop {
            match fs::remove_dir(&self.path) {
                Ok(()) => {
                    self.removed = true;
                    return Ok(());
                }
                Err(e) if e.raw_os_error() == Some(EBUSY) && began.elapsed() < settle => {
                    sleep(Duration::from_millis(1)).await;
                }
                Err(e) => return Err(ctx(e, "removing", &self.path)),
            }
        }
    }

    fn keyed(&self, file: &str) -> io::Result<Vec<(String, u64)>> {
        let path = self.path.join(file);
        let text = fs::read_to_string(&path).map_err(|e| ctx(e, "reading", &path))?;
        text.lines()
            .map(|l| {
                let (k, n) = l.split_once(' ').ok_or_else(|| malformed(&path, l))?;
                Ok((k.to_owned(), n.parse().map_err(|_| malformed(&path, l))?))
            })
            .collect()
    }

    fn single(&self, file: &str) -> io::Result<Option<u64>> {
        let path = self.path.join(file);
        match fs::read_to_string(&path) {
            Ok(t) => t
                .trim()
                .parse()
                .map(Some)
                .map_err(|_| malformed(&path, t.trim())),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(ctx(e, "reading", &path)),
        }
    }
}

fn val(entries: &[(String, u64)], key: &str, file: &str) -> io::Result<u64> {
    entries
        .iter()
        .find_map(|(k, n)| (k == key).then_some(*n))
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, format!("{file} has no {key}")))
}

impl Drop for Group {
    fn drop(&mut self) {
        if !self.removed
            && (fs::write(self.path.join("cgroup.kill"), "1").is_err()
                || fs::remove_dir(&self.path).is_err())
        {
            self.stranded.fetch_add(1, Ordering::Relaxed);
        }
    }
}
