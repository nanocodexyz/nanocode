use nanocode_sync::{AcquireError, Semaphore, SemaphorePermit};
use std::{
    collections::BTreeSet,
    fmt,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

pub const CALL_BASE: u64 = 40 << 20;
pub const CALL_PER_BYTE: u64 = 18;
const MEMORY_MIB: u64 = 1024;

pub struct Sizes {
    pub limit: Option<u64>,
    pub call: u64,
    pub together: Option<u64>,
    pub permits: usize,
    usage: Option<(PathBuf, u64)>,
    began: Instant,
    sampled: AtomicU64,
    used: AtomicU64,
}

impl Sizes {
    #[must_use]
    pub fn derive(limit: Option<u64>) -> Self {
        let cpus = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
        let call = limit.map_or(MEMORY_MIB << 20, |l| (MEMORY_MIB << 20).min(l / 4));
        let together = limit.map(|l| l / 3);
        let permits = together.map_or(cpus, |t| {
            cpus.min(
                usize::try_from(t / (128 << 20))
                    .unwrap_or(usize::MAX)
                    .max(1),
            )
        });
        let usage = limit.and_then(|l| usage_file().map(|f| (f, l / 100 * 90)));
        let used = usage.as_ref().map_or(0, |(f, _)| used(f));
        Self {
            limit,
            call,
            together,
            permits,
            usage,
            began: Instant::now(),
            sampled: AtomicU64::new(0),
            used: AtomicU64::new(used),
        }
    }

    #[must_use]
    pub fn describe(&self) -> String {
        let mib = |b: Option<u64>| b.map_or_else(|| "none".into(), |b| format!("{} MiB", b >> 20));
        format!(
            "container memory limit {}; a call holds at most {}; calls that reach no host hold at most {} together, run {} at once, and give way past {} in use",
            mib(self.limit),
            mib(Some(self.call)),
            mib(self.together),
            self.permits,
            mib(self.usage.as_ref().map(|(_, h)| *h))
        )
    }

    #[must_use]
    pub fn high(&self) -> bool {
        let Some((file, high)) = &self.usage else {
            return false;
        };
        let now = u64::try_from(self.began.elapsed().as_millis()).unwrap_or(u64::MAX);
        let seen = self.sampled.load(Ordering::Relaxed);
        if now.saturating_sub(seen) >= 25
            && self
                .sampled
                .compare_exchange(seen, now, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            self.used.store(used(file), Ordering::Relaxed);
        }
        self.used.load(Ordering::Relaxed) > *high
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stop {
    Call,
    Together,
}

#[derive(Clone, Copy, Debug)]
pub struct Stopped {
    pub stop: Stop,
    pub resident: u64,
    pub processes: usize,
    pub most: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Busy {
    TooLarge { expected: u64, call: u64 },
    Memory { wait: Duration },
    Cpu { wait: Duration },
    Short,
}

impl fmt::Display for Busy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge { expected, call } => write!(
                f,
                "The input is too large for this backend's shell: it would hold about {} MiB, more than the {} MiB a call may. Nothing ran; work on part of it at a time.",
                expected >> 20,
                call >> 20
            ),
            Self::Memory { wait } => write!(
                f,
                "The shell is busy: its calls on this backend had all the memory it can spare for {}s. Nothing ran; try again shortly.",
                wait.as_secs()
            ),
            Self::Cpu { wait } => write!(
                f,
                "The shell is busy: every CPU of this backend ran other calls for {}s. Nothing ran; try again shortly.",
                wait.as_secs()
            ),
            Self::Short => f.write_str("The shell is busy: this backend is short of memory. Nothing ran; try again shortly."),
        }
    }
}

pub struct Admitted<'a> {
    _cpu: SemaphorePermit<'a>,
    _reserved: Option<SemaphorePermit<'a>>,
    expected: u64,
    waited: Duration,
}

impl Admitted<'_> {
    #[must_use]
    pub const fn expected(&self) -> u64 {
        self.expected
    }

    #[must_use]
    pub const fn waited(&self) -> Duration {
        self.waited
    }
}

pub struct Budget {
    sizes: Sizes,
    computing: Semaphore,
    cpu_wait: Duration,
    room: Option<Semaphore>,
    slots: Box<[Slot]>,
    total: AtomicU64,
    calls: AtomicU64,
}

#[derive(Default)]
struct Slot {
    call: AtomicU64,
    reserved: AtomicU64,
    held: AtomicU64,
}

fn scaled(bytes: usize) -> u64 {
    u64::try_from(bytes)
        .unwrap_or(u64::MAX)
        .saturating_mul(CALL_PER_BYTE)
}

fn mib(bytes: u64) -> u32 {
    u32::try_from(bytes.div_ceil(1 << 20)).unwrap_or(u32::MAX)
}

impl Budget {
    #[must_use]
    pub fn new(sizes: Sizes, cpu_wait: Duration) -> Self {
        Self {
            computing: Semaphore::new(sizes.permits),
            cpu_wait,
            room: sizes
                .together
                .map(|t| Semaphore::new(usize::try_from(t >> 20).unwrap_or(usize::MAX))),
            slots: (0..sizes.permits.max(1)).map(|_| Slot::default()).collect(),
            sizes,
            total: AtomicU64::new(0),
            calls: AtomicU64::new(0),
        }
    }

    #[must_use]
    pub const fn sizes(&self) -> &Sizes {
        &self.sizes
    }

    pub async fn admit(&self, bytes: usize) -> Result<Admitted<'_>, Busy> {
        let expected = scaled(bytes).saturating_add(CALL_BASE);
        if expected > self.sizes.call || self.sizes.together.is_some_and(|t| expected > t) {
            return Err(Busy::TooLarge {
                expected,
                call: self.sizes.call,
            });
        }
        let began = Instant::now();
        let on_err = |busy| {
            move |e| match e {
                AcquireError::Closed => Busy::Short,
                AcquireError::Busy => busy,
            }
        };
        let reserved = match &self.room {
            None => None,
            Some(room) => Some(
                room.acquire_many_within(mib(expected), nanocode_platform::sleep(self.cpu_wait))
                    .await
                    .map_err(on_err(Busy::Memory {
                        wait: self.cpu_wait,
                    }))?,
            ),
        };
        let left = self.cpu_wait.saturating_sub(began.elapsed());
        let permit = self
            .computing
            .acquire_within(nanocode_platform::sleep(left))
            .await
            .map_err(on_err(Busy::Cpu {
                wait: self.cpu_wait,
            }))?;
        if self.sizes.high() {
            return Err(Busy::Short);
        }
        Ok(Admitted {
            _cpu: permit,
            _reserved: reserved,
            expected,
            waited: began.elapsed(),
        })
    }

    pub fn charge<'a>(
        &'a self,
        held: &mut Vec<SemaphorePermit<'a>>,
        base: u64,
        bytes: usize,
    ) -> Result<(), Busy> {
        let more = scaled(bytes);
        let holding: u64 = held.iter().map(|p| p.num_permits() as u64).sum::<u64>() << 20;
        let expected = base.saturating_add(holding).saturating_add(more);
        if expected > self.sizes.call {
            return Err(Busy::TooLarge {
                expected,
                call: self.sizes.call,
            });
        }
        let Some(room) = &self.room else {
            return Ok(());
        };
        held.push(room.try_acquire_many(mib(more)).map_err(|_| Busy::Memory {
            wait: Duration::ZERO,
        })?);
        Ok(())
    }

    #[must_use]
    pub fn stopped(&self, stop: Stop) -> String {
        match stop {
            Stop::Call => format!(
                "The call used more than {} MiB of memory and was stopped: give it less input, or work on part of it at a time.",
                self.sizes.call >> 20
            ),
            Stop::Together => format!(
                "The shell's calls on this backend held more memory together than it can spare (at most {} MiB), and this one, the largest, was stopped: try again shortly, or give it less input.",
                self.sizes.together.unwrap_or_default() >> 20
            ),
        }
    }

    pub async fn watch(&self, pid: Option<u32>, admitted: Option<&Admitted<'_>>) -> Stopped {
        let together = admitted.and_then(|a| {
            let most = self.sizes.together?;
            let call = self.calls.fetch_add(1, Ordering::Relaxed);
            let slot = self.slots.iter().position(|s| {
                s.call
                    .compare_exchange(0, call + 1, Ordering::AcqRel, Ordering::Relaxed)
                    .is_ok()
            })?;
            self.slots[slot]
                .reserved
                .store(a.expected, Ordering::Relaxed);
            self.slots[slot].held.store(0, Ordering::Relaxed);
            self.total.fetch_add(a.expected, Ordering::Relaxed);
            Some(Together {
                budget: self,
                call,
                slot,
                most,
                expected: a.expected,
            })
        });
        let Some(pid) = pid else {
            return std::future::pending().await;
        };
        let (mut adjusted, own) = (BTreeSet::new(), std::env::current_exe().ok());
        let every = Duration::from_millis(if together.is_some() { 25 } else { 100 });
        loop {
            let tree = processes(pid);
            let resident = holding(&tree, own.as_deref(), &mut adjusted);
            let stop = if resident > self.sizes.call {
                Some((Stop::Call, self.sizes.call))
            } else {
                together
                    .as_ref()
                    .filter(|t| t.over(resident))
                    .map(|t| (Stop::Together, t.most))
            };
            if let Some((stop, most)) = stop {
                for &p in &tree {
                    if let Ok(p) = i32::try_from(p)
                        && p != 0
                    {
                        nanocode_platform::unix::signal_process(p, nanocode_sys::libc::SIGKILL)
                            .ok();
                    }
                }
                return Stopped {
                    stop,
                    resident,
                    processes: tree.len(),
                    most,
                };
            }
            nanocode_platform::sleep(every).await;
        }
    }

    fn picked(&self, weigh: impl Fn(u64, u64) -> Option<u64>) -> Option<u64> {
        self.slots
            .iter()
            .filter_map(|s| {
                let call = s.call.load(Ordering::Acquire).checked_sub(1)?;
                Some((
                    weigh(
                        s.reserved.load(Ordering::Relaxed),
                        s.held.load(Ordering::Relaxed),
                    )?,
                    call,
                ))
            })
            .max()
            .map(|(_, call)| call)
    }
}

struct Together<'a> {
    budget: &'a Budget,
    call: u64,
    slot: usize,
    most: u64,
    expected: u64,
}

impl Together<'_> {
    fn over(&self, resident: u64) -> bool {
        let before = self.budget.slots[self.slot]
            .held
            .swap(resident, Ordering::Relaxed)
            .max(self.expected);
        let after = resident.max(self.expected);
        let total = if after >= before {
            self.budget
                .total
                .fetch_add(after - before, Ordering::Relaxed)
                + (after - before)
        } else {
            self.budget
                .total
                .fetch_sub(before - after, Ordering::Relaxed)
                - (before - after)
        };
        (total > self.most && self.budget.picked(|r, h| (h > r).then(|| h - r)) == Some(self.call))
            || (self.budget.sizes.high()
                && self.budget.picked(|r, h| Some(r.max(h))) == Some(self.call))
    }
}

impl Drop for Together<'_> {
    fn drop(&mut self) {
        let slot = &self.budget.slots[self.slot];
        let weight = slot.held.load(Ordering::Relaxed).max(self.expected);
        self.budget.total.fetch_sub(weight, Ordering::Relaxed);
        slot.call.store(0, Ordering::Release);
    }
}

fn cgroups() -> Vec<(&'static str, String, bool)> {
    std::fs::read_to_string("/proc/self/cgroup")
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let mut parts = line.splitn(3, ':');
            let (_, ctrl, path) = (parts.next()?, parts.next()?, parts.next()?);
            if ctrl.is_empty() {
                Some(("/sys/fs/cgroup", path.to_owned(), true))
            } else if ctrl.split(',').any(|c| c == "memory") {
                Some(("/sys/fs/cgroup/memory", path.to_owned(), false))
            } else {
                None
            }
        })
        .collect()
}

#[must_use]
pub fn container_limit() -> Option<u64> {
    let total = std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|info| {
            let kib = info.lines().find_map(|l| l.strip_prefix("MemTotal:"))?;
            kib.trim()
                .trim_end_matches("kB")
                .trim()
                .parse::<u64>()
                .ok()
                .map(|k| k * 1024)
        });
    let mut limits = Vec::new();
    for (root, path, v2) in cgroups() {
        let file = if v2 {
            "memory.max"
        } else {
            "memory.limit_in_bytes"
        };
        let mut dir = PathBuf::from(root).join(path.trim_start_matches('/'));
        loop {
            limits.extend(std::fs::read_to_string(dir.join(file)).ok());
            if dir == Path::new(root) || !dir.pop() {
                break;
            }
        }
    }
    if limits.is_empty() {
        limits.extend(std::fs::read_to_string("/sys/fs/cgroup/memory.max").ok());
        limits.extend(std::fs::read_to_string("/sys/fs/cgroup/memory/memory.limit_in_bytes").ok());
    }
    limits
        .iter()
        .filter_map(|t| t.trim().parse::<u64>().ok().filter(|&l| l < (1 << 50)))
        .min()
        .filter(|l| total.is_none_or(|t| *l < t))
}

fn used(file: &Path) -> u64 {
    std::fs::read_to_string(file)
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0)
}

fn usage_file() -> Option<PathBuf> {
    cgroups().into_iter().find_map(|(root, path, v2)| {
        let name = if v2 {
            "memory.current"
        } else {
            "memory.usage_in_bytes"
        };
        let file = Path::new(root)
            .join(path.trim_start_matches('/'))
            .join(name);
        file.exists().then_some(file)
    })
}

fn holding(tree: &[u32], own: Option<&Path>, adjusted: &mut BTreeSet<u32>) -> u64 {
    for &p in tree {
        if adjusted.insert(p) {
            std::fs::write(format!("/proc/{p}/oom_score_adj"), "1000").ok();
        }
    }
    tree.iter()
        .filter(|&&p| {
            !own.is_some_and(|o| std::fs::read_link(format!("/proc/{p}/exe")).is_ok_and(|e| e == o))
        })
        .map(|&p| {
            let status = std::fs::read_to_string(format!("/proc/{p}/status")).ok();
            status
                .and_then(|s| {
                    s.lines()
                        .find(|l| l.starts_with("VmRSS:"))?
                        .split_whitespace()
                        .nth(1)?
                        .parse::<u64>()
                        .ok()
                })
                .map_or(0, |kib| kib << 10)
        })
        .sum()
}

fn processes(pid: u32) -> Vec<u32> {
    let (mut found, mut next) = (vec![pid], 0);
    while let Some(&p) = found.get(next) {
        next += 1;
        let Ok(threads) = std::fs::read_dir(format!("/proc/{p}/task")) else {
            continue;
        };
        for thread in threads.flatten() {
            let children =
                std::fs::read_to_string(thread.path().join("children")).unwrap_or_default();
            found.extend(
                children
                    .split_whitespace()
                    .filter_map(|c| c.parse::<u32>().ok()),
            );
        }
    }
    found
}
