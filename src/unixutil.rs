//! Linux/Unix counterparts of `winutil`: process groups instead of job objects,
//! `/proc/meminfo` for memory, signals instead of `taskkill`.

use std::collections::HashMap;
use std::process::Command;
use std::sync::atomic::{AtomicI32, Ordering};

/// A process group. The server is started as the leader of its own group, so
/// everything it starts (npx -> node -> ...) is in the group and is killed
/// together when the job is dropped.
///
/// Unlike a Windows job object, a group does not die by itself if Dozer is
/// killed with SIGKILL. To limit that, the direct child gets `PR_SET_PDEATHSIG`
/// (see `configure_command`); grandchildren it started can outlive a crash.
pub struct Job(AtomicI32);

impl Job {
    pub fn new() -> anyhow::Result<Self> {
        Ok(Self(AtomicI32::new(0)))
    }

    /// `configure_command` made the child its own group leader, so its pid is the group id.
    pub fn assign(&self, child: &std::process::Child) -> anyhow::Result<()> {
        self.0.store(child.id() as i32, Ordering::Relaxed);
        Ok(())
    }

    pub fn terminate(&self) {
        let pgid = self.0.load(Ordering::Relaxed);
        if pgid > 1 {
            unsafe {
                libc::kill(-pgid, libc::SIGKILL);
            }
        }
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        self.terminate();
    }
}

/// Starts the command from one thread that lives as long as Dozer does.
///
/// `PR_SET_PDEATHSIG` fires when the *thread* that started the child ends, not
/// the process. The gateway handles each HTTP request on a short-lived thread,
/// so spawning there would kill a server as soon as its request was answered.
pub fn spawn_command(cmd: Command) -> std::io::Result<std::process::Child> {
    use std::sync::mpsc::{Sender, channel};
    use std::sync::{Mutex, OnceLock};
    type Job = (Command, Sender<std::io::Result<std::process::Child>>);
    static SPAWNER: OnceLock<Mutex<Sender<Job>>> = OnceLock::new();
    let tx = SPAWNER.get_or_init(|| {
        let (tx, rx) = channel::<Job>();
        std::thread::Builder::new()
            .name("spawner".into())
            .spawn(move || {
                for (mut cmd, reply) in rx {
                    let _ = reply.send(cmd.spawn());
                }
            })
            .expect("cannot start the spawner thread");
        Mutex::new(tx)
    });
    let (reply_tx, reply_rx) = channel();
    tx.lock().unwrap().send((cmd, reply_tx)).map_err(|_| std::io::Error::other("spawner thread is gone"))?;
    reply_rx.recv().map_err(|_| std::io::Error::other("spawner thread is gone"))?
}

fn termination_signals() -> libc::sigset_t {
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            libc::sigaddset(&mut set, sig);
        }
        set
    }
}

/// Blocks SIGTERM, SIGINT and SIGHUP. Call it first thing in `main`: threads inherit the mask, so
/// afterwards only the thread of `on_terminate` can receive them.
pub fn block_termination_signals() {
    let set = termination_signals();
    unsafe {
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
    }
}

/// Runs `cleanup` once when Dozer gets SIGTERM, SIGINT or SIGHUP (logout, `systemctl stop`, Ctrl+C), then exits.
pub fn on_terminate(cleanup: impl Fn() + Send + 'static) {
    let set = termination_signals();
    let _ = std::thread::Builder::new().name("signals".into()).spawn(move || unsafe {
        let mut sig = 0;
        if libc::sigwait(&set, &mut sig) == 0 {
            cleanup();
            std::process::exit(0);
        }
    });
}

/// Makes the command start in its own process group and die with Dozer.
/// Start it with `spawn_command`, so the death signal follows Dozer and not a request thread.
pub fn configure_command(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;
    cmd.process_group(0);
    unsafe {
        cmd.pre_exec(|| {
            // If Dozer exits or crashes, the kernel kills this process.
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong, 0, 0, 0);
            Ok(())
        });
    }
}

#[derive(Clone, Copy, Default, Debug)]
pub struct MemoryStatus {
    pub total: u64,
    pub available: u64,
    pub commit_limit: u64,
    pub commit_available: u64,
}

fn meminfo() -> HashMap<String, u64> {
    let text = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    parse_meminfo(&text)
}

/// Values in bytes (the file lists kB).
fn parse_meminfo(text: &str) -> HashMap<String, u64> {
    text.lines()
        .filter_map(|line| {
            let (key, rest) = line.split_once(':')?;
            let kb: u64 = rest.split_whitespace().next()?.parse().ok()?;
            Some((key.to_string(), kb * 1024))
        })
        .collect()
}

pub fn memory_status() -> MemoryStatus {
    status_from(&meminfo())
}

fn status_from(m: &HashMap<String, u64>) -> MemoryStatus {
    let get = |k: &str| m.get(k).copied().unwrap_or(0);
    let total = get("MemTotal");
    // Old kernels have no MemAvailable; free + cache is the usual estimate.
    let available = m.get("MemAvailable").copied().unwrap_or_else(|| get("MemFree") + get("Cached") + get("Buffers"));
    MemoryStatus {
        total,
        available,
        commit_limit: total + get("SwapTotal"),
        commit_available: available + get("SwapFree"),
    }
}

/// Direct parent of each process, from /proc/<pid>/stat.
fn parents() -> HashMap<u32, u32> {
    let mut map = HashMap::new();
    for entry in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else { continue };
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else { continue };
        if let Some(ppid) = parse_ppid(&stat) {
            map.insert(pid, ppid);
        }
    }
    map
}

/// The command name sits in parentheses and may itself contain spaces or `)`,
/// so the fields after it start after the LAST `)`.
fn parse_ppid(stat: &str) -> Option<u32> {
    let rest = &stat[stat.rfind(')')? + 1..];
    rest.split_whitespace().nth(1)?.parse().ok()
}

/// `root` and everything below it, deepest first.
fn tree_deepest_first(root: u32, parents: &HashMap<u32, u32>) -> Vec<u32> {
    let mut order = vec![root];
    let mut i = 0;
    while i < order.len() {
        let cur = order[i];
        for (&pid, &pp) in parents {
            if pp == cur && !order.contains(&pid) {
                order.push(pid);
            }
        }
        i += 1;
    }
    order.reverse();
    order
}

/// Ends a process tree. `force: false` sends SIGTERM (a polite request to quit,
/// like clicking X, so apps can save); `force: true` sends SIGKILL.
pub fn end_tree(pid: u32, force: bool) -> bool {
    if pid <= 1 {
        return false;
    }
    let signal = if force { libc::SIGKILL } else { libc::SIGTERM };
    let mut root_ok = false;
    for p in tree_deepest_first(pid, &parents()) {
        let ok = unsafe { libc::kill(p as i32, signal) } == 0;
        if p == pid {
            root_ok = ok;
        }
    }
    root_ok
}

/// Runs a command; returns (ok, stdout+stderr).
pub fn run_hidden(program: &str, args: &[&str]) -> (bool, String) {
    match Command::new(program).args(args).output() {
        Ok(o) => {
            let mut text = String::from_utf8_lossy(&o.stdout).into_owned();
            text.push_str(&String::from_utf8_lossy(&o.stderr));
            (o.status.success(), text.trim().to_string())
        }
        Err(err) => (false, err.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meminfo_is_read_in_bytes() {
        let m = parse_meminfo("MemTotal:       16000000 kB\nMemFree: 1000 kB\nMemAvailable:    8000000 kB\nSwapTotal: 2000000 kB\nSwapFree: 1500000 kB\n");
        let s = status_from(&m);
        assert_eq!(s.total, 16_000_000 * 1024);
        assert_eq!(s.available, 8_000_000 * 1024);
        assert_eq!(s.commit_limit, 18_000_000 * 1024);
        assert_eq!(s.commit_available, 9_500_000 * 1024);
    }

    #[test]
    fn missing_memavailable_falls_back() {
        let m = parse_meminfo("MemTotal: 1000 kB\nMemFree: 100 kB\nBuffers: 50 kB\nCached: 200 kB\n");
        assert_eq!(status_from(&m).available, 350 * 1024);
    }

    #[test]
    fn ppid_survives_odd_command_names() {
        assert_eq!(parse_ppid("42 (my (weird) app) S 7 42 42 0 -1"), Some(7));
        assert_eq!(parse_ppid("1 (systemd) S 0 1 1 0 -1"), Some(0));
    }

    #[test]
    fn tree_is_ordered_deepest_first() {
        let parents: HashMap<u32, u32> = [(2, 1), (3, 2), (4, 2), (5, 3), (9, 8)].into_iter().collect();
        let order = tree_deepest_first(2, &parents);
        assert_eq!(order.last(), Some(&2));
        assert_eq!(order.len(), 4, "2 and its descendants 3, 4 and 5");
        assert!(!order.contains(&9));
        let pos = |p| order.iter().position(|&x| x == p).unwrap();
        assert!(pos(5) < pos(3));
    }

    #[test]
    fn child_outlives_the_thread_that_asked_for_it() {
        let mut child = std::thread::spawn(|| {
            let mut cmd = Command::new("sleep");
            cmd.arg("30");
            configure_command(&mut cmd);
            spawn_command(cmd).unwrap()
        })
        .join()
        .unwrap();
        // The requesting thread has ended; the death signal must not have fired.
        std::thread::sleep(std::time::Duration::from_millis(500));
        assert!(child.try_wait().unwrap().is_none(), "child was killed when the requesting thread ended");
        child.kill().unwrap();
        let _ = child.wait();
    }

    #[test]
    fn group_kill_takes_the_whole_tree() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 30 & sleep 30; wait"]);
        configure_command(&mut cmd);
        let mut child = spawn_command(cmd).unwrap();
        let job = Job::new().unwrap();
        job.assign(&child).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));
        job.terminate();
        assert!(child.wait().is_ok());
        // Nothing of the group is left once init has reaped the killed grandchildren.
        let gone = (0..50).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(100));
            let probe = unsafe { libc::kill(-(child.id() as i32), 0) };
            probe == -1
        });
        assert!(gone, "processes of the group are still running");
    }
}
