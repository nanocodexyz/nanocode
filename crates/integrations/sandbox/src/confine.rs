use crate::{SYSTEM, cgroup};
use nanocode_executor::process::Command;
use nanocode_sys::{
    libc,
    unix::{
        self,
        confine::{self as sys, SocketFilter},
    },
};
use serde::{Deserialize, Serialize};
use std::{
    error::Error,
    fs::{File, OpenOptions},
    io::{self, PipeWriter},
    os::{
        fd::{AsFd, AsRawFd, IntoRawFd, OwnedFd, RawFd},
        unix::{fs::OpenOptionsExt, net::UnixStream, process::CommandExt},
    },
    path::{Path, PathBuf},
};

pub const ARGUMENT: &str = "tool-sandbox";
pub const CHANNEL: &str = "tool-channel";
pub const CHANNEL_DESCRIPTOR: RawFd = 3;

const FS_READ_FILE: u64 = 1 << 2;
const FS_READ_DIR: u64 = 1 << 3;
const FS_READ: u64 = (1 << 0) | FS_READ_FILE | FS_READ_DIR;
const FS_DEVICE: u64 = (1 << 1) | FS_READ_FILE | (1 << 15);
const FS_FILE: u64 = (1 << 0) | (1 << 1) | FS_READ_FILE | (1 << 14) | (1 << 15);
const FS_ALL_V6: u64 = (1 << 16) - 1;
const NET_CONNECT_TCP: u64 = 1 << 1;

const DEVICES: [&str; 5] = [
    "/dev/null",
    "/dev/zero",
    "/dev/full",
    "/dev/random",
    "/dev/urandom",
];

pub struct Channel {
    pub host: UnixStream,
    pub program: OwnedFd,
    pub input: PipeWriter,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Policy {
    pub read: Vec<PathBuf>,
    pub write: PathBuf,
    pub port: u16,
}

fn other(e: impl Into<Box<dyn Error + Send + Sync>>) -> io::Error {
    io::Error::other(e)
}

pub fn channel() -> io::Result<Channel> {
    let (host, program) = UnixStream::pair()?;
    let (reader, input) = io::pipe()?;
    unix::send_descriptor(&host, reader.as_fd())?;
    Ok(Channel {
        host,
        program: program.into(),
        input,
    })
}

fn take_channel() -> io::Result<()> {
    let ch = unix::duplicate_close_on_exec(io::stdin(), CHANNEL_DESCRIPTOR)?;
    if ch.as_raw_fd() != CHANNEL_DESCRIPTOR {
        return Err(other("the channel's descriptor is taken"));
    }
    let input =
        unix::receive_descriptor(&ch)?.ok_or_else(|| other("no input came with the channel"))?;
    unix::redirect_input(&input)?;
    unix::set_close_on_exec(&ch, false)?;
    let _ = ch.into_raw_fd();
    Ok(())
}

pub fn check() -> io::Result<()> {
    ruleset()?;
    filter()?;
    Ok(())
}

fn ruleset() -> io::Result<OwnedFd> {
    if sys::landlock_abi_version().unwrap_or(0) < 6 {
        return Err(other("Landlock ABI 6 (Linux 6.12) is required"));
    }
    sys::landlock_create_ruleset(FS_ALL_V6, 0b11, 0b11)
        .map_err(|e| other(format!("Landlock ABI 6 (Linux 6.12) is required: {e}")))
}

fn add_paths<P: AsRef<Path>>(
    fd: &OwnedFd,
    paths: impl IntoIterator<Item = P>,
    access: u64,
) -> io::Result<()> {
    for path in paths {
        let Ok(parent) = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_CLOEXEC)
            .open(path.as_ref())
        else {
            continue;
        };
        let mask = if sys::is_directory(&parent)? {
            access
        } else {
            access & FS_FILE
        };
        sys::landlock_add_path_beneath_rule(fd, &parent, mask)?;
    }
    Ok(())
}

const fn s(code: u16, k: u32) -> SocketFilter {
    SocketFilter {
        code,
        jt: 0,
        jf: 0,
        k,
    }
}

const fn j(code: u16, k: u32, jt: u8, jf: u8) -> SocketFilter {
    SocketFilter { code, jt, jf, k }
}

fn filter() -> io::Result<Vec<SocketFilter>> {
    const LD: u16 = 0x20;
    const AND: u16 = 0x54;
    const JEQ: u16 = 0x15;
    const JGE: u16 = 0x35;
    const RET: u16 = 0x06;
    const ALLOW: u32 = 0x7fff_0000;

    let arch = match std::env::consts::ARCH {
        "x86_64" => 62,
        "aarch64" => 183,
        "riscv64" => 243,
        name => return Err(other(format!("Invalid target arch: {name}."))),
    } | 0xc000_0000;
    let eperm = 0x0005_0000 | (u32::try_from(libc::EPERM).map_err(other)? & 0xffff);
    let fast_open = u32::try_from(libc::MSG_FASTOPEN).map_err(other)?;

    let mut p = Vec::with_capacity(64);
    if std::env::consts::ARCH == "x86_64" {
        p.extend([s(LD, 0), j(JGE, 0x4000_0000, 0, 1), s(RET, eperm)]);
    }
    p.extend([s(LD, 4), j(JEQ, arch, 1, 0), s(RET, 0x8000_0000), s(LD, 0)]);
    for nr in [
        libc::SYS_io_uring_setup,
        libc::SYS_io_uring_enter,
        libc::SYS_io_uring_register,
        libc::SYS_listen,
        libc::SYS_accept,
        libc::SYS_accept4,
        libc::SYS_setsid,
        libc::SYS_setpgid,
    ] {
        p.extend([j(JEQ, nr as u32, 0, 1), s(RET, eperm)]);
    }
    for (nr, arg) in [
        (libc::SYS_sendto, 3u32),
        (libc::SYS_sendmsg, 2),
        (libc::SYS_sendmmsg, 3),
    ] {
        p.extend([
            j(JEQ, nr as u32, 0, 5),
            s(LD, 16 + arg * 8),
            s(AND, fast_open),
            j(JEQ, fast_open, 0, 1),
            s(RET, eperm),
            s(RET, ALLOW),
        ]);
    }
    p.extend([
        j(JEQ, libc::SYS_socket as u32, 0, 10),
        s(LD, 16),
        j(JEQ, libc::AF_INET as u32, 1, 0),
        j(JEQ, libc::AF_INET6 as u32, 0, 6),
        s(LD, 24),
        s(AND, 0xf),
        j(JEQ, libc::SOCK_STREAM as u32, 0, 3),
        s(LD, 32),
        j(JEQ, 0, 2, 0),
        j(JEQ, libc::IPPROTO_TCP as u32, 1, 0),
        s(RET, eperm),
        s(RET, ALLOW),
    ]);
    Ok(p)
}

fn confine(policy: &Policy, own: &File) -> io::Result<()> {
    let fd = ruleset()?;
    add_paths(&fd, SYSTEM, FS_READ)?;
    add_paths(&fd, &policy.read, FS_READ)?;
    add_paths(&fd, ["/"], FS_READ_DIR)?;
    sys::landlock_add_path_beneath_rule(&fd, own, FS_READ_FILE)?;
    add_paths(&fd, DEVICES, FS_DEVICE)?;
    add_paths(&fd, [&policy.write], FS_ALL_V6)?;
    sys::landlock_add_net_port_rule(&fd, u64::from(policy.port), NET_CONNECT_TCP)?;
    sys::set_no_new_privileges()?;
    sys::landlock_restrict_self(&fd, 0)?;
    sys::install_seccomp_filter(&filter()?).map_err(other)
}

impl Policy {
    pub fn command(&self, launcher: &Path, program: &Path) -> io::Result<Command> {
        self.command_joined(launcher, None, false, program)
    }

    pub fn command_with_channel(&self, launcher: &Path, program: &Path) -> io::Result<Command> {
        self.command_joined(launcher, None, true, program)
    }

    pub fn command_joined(
        &self,
        launcher: &Path,
        procs: Option<&Path>,
        channel: bool,
        program: &Path,
    ) -> io::Result<Command> {
        let mut cmd = Command::new(launcher);
        if let Some(procs) = procs {
            cmd.arg(cgroup::ARGUMENT).arg(procs);
        }
        if channel {
            cmd.arg(CHANNEL);
        }
        cmd.arg(ARGUMENT)
            .arg(serde_json::to_string(self)?)
            .arg(program)
            .current_dir(&self.write)
            .process_group(0)
            .env_clear()
            .env("HOME", &self.write)
            .env("TMPDIR", &self.write)
            .kill_on_drop(true);
        Ok(cmd)
    }
}

pub fn launch_if_requested() {
    let mut args = std::env::args_os().skip(1).peekable();
    let joined = args.next_if(|a| a == cgroup::ARGUMENT).is_some();
    let procs = joined.then(|| args.next()).flatten();
    let channel = args.next_if(|a| a == CHANNEL).is_some();
    let confined = args.next_if(|a| a == ARGUMENT).is_some();
    if !joined && !channel && !confined {
        return;
    }
    let res = (|| -> io::Result<io::Error> {
        if joined {
            cgroup::join(Path::new(&procs.ok_or_else(|| other("no cgroup"))?))?;
        }
        if channel {
            take_channel()?;
        }
        if confined {
            let raw = args.next().ok_or_else(|| other("no policy"))?;
            let policy: Policy =
                serde_json::from_str(raw.to_str().ok_or_else(|| other("policy is not UTF-8"))?)?;
            let own = File::open(format!("/proc/{}", std::process::id()))?;
            unix::set_close_on_exec(&own, false)?;
            confine(&policy, &own).map_err(|e| other(format!("confining: {e}")))?;
        }
        let program = args.next().ok_or_else(|| other("no program"))?;
        Ok(std::process::Command::new(program).args(args).exec())
    })();
    match res {
        Ok(e) | Err(e) => eprintln!("{ARGUMENT}: {e}"),
    }
    std::process::exit(126);
}
