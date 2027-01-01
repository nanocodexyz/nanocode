use nanocode_executor::process::Command as AsyncCommand;
use nanocode_io::{AsyncReadExt as _, AsyncWriteExt as _};
use std::{
    collections::HashSet,
    io,
    os::{
        fd::{AsRawFd, RawFd},
        unix::process::CommandExt,
    },
    process::{Command, ExitCode, ExitStatus, Stdio},
    time::{Duration, Instant},
};

const ARGUMENT: &str = "read-outputs";
pub const TERMINATED: u8 = 128 + nanocode_sys::libc::SIGTERM as u8;

pub enum Input<'a> {
    Bytes(&'a [u8]),
    File(std::fs::File),
}

pub struct Bounded {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub cut: bool,
}

pub async fn bounded(
    command: &mut AsyncCommand,
    stdin: Option<Input<'_>>,
    limit: usize,
    timeout: Duration,
) -> io::Result<Option<Bounded>> {
    let (input, bytes) = match stdin {
        None => (Stdio::null(), None),
        Some(Input::Bytes(bytes)) => (Stdio::piped(), Some(bytes)),
        Some(Input::File(file)) => (Stdio::from(file), None),
    };
    let mut child = command
        .stdin(input)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .kill_on_drop(true)
        .spawn()?;
    let group = child
        .id()
        .and_then(|id| i32::try_from(id).ok())
        .filter(|&id| id != 0);
    let (pipe, mut output) = (child.stdin.take(), child.stdout.take());
    let work = async {
        let write = async {
            if let (Some(mut pipe), Some(bytes)) = (pipe, bytes) {
                drop(pipe.write_all(bytes).await);
                drop(pipe.shutdown().await);
            }
        };
        let read = async {
            let (mut kept, mut cut) = (Vec::new(), false);
            let mut chunk = vec![0; 64 * 1024];
            if let Some(output) = output.as_mut() {
                loop {
                    let read = output.read(&mut chunk).await?;
                    if read == 0 {
                        break;
                    }
                    let room = limit.saturating_sub(kept.len());
                    cut |= read > room;
                    kept.extend_from_slice(&chunk[..read.min(room)]);
                }
            }
            io::Result::Ok((kept, cut))
        };
        let ((), read) = nanocode_sync::join!(write, read);
        let status = child.wait().await?;
        let (stdout, cut) = read?;
        io::Result::Ok(Bounded {
            status,
            stdout,
            cut,
        })
    };
    let finished = nanocode_platform::timeout(timeout, work).await;
    if finished.is_err()
        && let Some(group) = group
    {
        nanocode_platform::unix::signal_group(group, nanocode_sys::libc::SIGKILL).ok();
    }
    finished.map_or(Ok(None), |bounded| bounded.map(Some))
}

fn reads(command: &mut Command) -> io::Result<bool> {
    let outputs = super::process::open_outputs();
    if outputs.is_empty() {
        return Ok(false);
    }
    command.arg(ARGUMENT);
    for output in &outputs {
        nanocode_sys::unix::set_close_on_exec(output, false)?;
        command.arg(output.as_raw_fd().to_string());
    }
    Ok(true)
}

pub fn hand_over(mut command: Command) -> io::Result<u8> {
    if !reads(&mut command)? {
        return Ok(TERMINATED);
    }
    Err(command.exec())
}

pub fn leave_reader(mut command: Command) -> io::Result<bool> {
    if !reads(&mut command)? {
        return Ok(false);
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()?;
    Ok(true)
}

pub fn read_outputs_if_requested() -> Option<ExitCode> {
    let mut args = std::env::args().skip(1);
    (args.next()? == ARGUMENT).then(|| {
        std::thread::spawn(nanocode_sys::unix::reap_children);
        let readers: Vec<_> = args
            .filter_map(|fd| fd.parse::<RawFd>().ok())
            .filter_map(|fd| nanocode_sys::unix::inherited_descriptor(fd).ok())
            .map(|output| {
                std::thread::spawn(move || {
                    if let Ok(flags) = nanocode_sys::unix::status_flags(&output) {
                        let _ = nanocode_sys::unix::set_status_flags(
                            &output,
                            flags & !nanocode_sys::libc::O_NONBLOCK,
                        );
                    }
                    let _ = io::copy(&mut std::fs::File::from(output), &mut io::sink());
                })
            })
            .collect();
        for reader in readers {
            let _ = reader.join();
        }
        ExitCode::from(TERMINATED)
    })
}

pub fn terminate_marked(variable: &str, value: &str, grace: Duration) -> usize {
    let needle = format!("{variable}={value}");
    let (me, group) = (
        std::process::id().cast_signed(),
        nanocode_platform::unix::process_group(),
    );
    let escaped = || -> Vec<i32> {
        marked(&needle)
            .into_iter()
            .filter(|&(pid, of)| pid != me && of != group)
            .map(|(pid, _)| pid)
            .collect()
    };
    let mut ended: HashSet<i32> = escaped().into_iter().collect();
    if ended.is_empty() {
        return 0;
    }
    for &pid in &ended {
        let _ = nanocode_platform::unix::signal_process(pid, nanocode_sys::libc::SIGTERM);
    }
    let until = Instant::now() + grace;
    while Instant::now() < until && !escaped().is_empty() {
        std::thread::sleep(Duration::from_millis(50));
    }
    for _ in 0..5 {
        let found = escaped();
        if found.is_empty() {
            break;
        }
        for &pid in &found {
            let _ = nanocode_platform::unix::signal_process(pid, nanocode_sys::libc::SIGKILL);
        }
        ended.extend(found);
    }
    ended.len()
}

#[cfg(target_os = "linux")]
fn marked(needle: &str) -> Vec<(i32, i32)> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let pid: i32 = entry.file_name().to_str()?.parse().ok()?;
            let env = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
            env.split(|&b| b == 0)
                .any(|var| var == needle.as_bytes())
                .then_some(())?;
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
            let pgid = stat
                .rsplit_once(')')?
                .1
                .split_whitespace()
                .nth(2)?
                .parse()
                .ok()?;
            Some((pid, pgid))
        })
        .collect()
}

#[cfg(not(target_os = "linux"))]
fn marked(needle: &str) -> Vec<(i32, i32)> {
    let Ok(output) = Command::new("/bin/ps")
        .args(["-axwwE", "-o", "pid=,pgid=,command="])
        .stderr(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let (pid, pgid) = (words.next()?.parse().ok()?, words.next()?.parse().ok()?);
            words.any(|w| w == needle).then_some((pid, pgid))
        })
        .collect()
}
