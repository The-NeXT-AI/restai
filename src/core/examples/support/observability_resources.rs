//! Opt-in Linux benchmark placement and accounting, not production policy.
//! CPU masks are verified throughout the timed interval. Never silently degrade
//! an isolation experiment to a whole-process quota or an affinity hint.
use serde_json::{Value, json};
use std::{
    fs,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

#[derive(Clone, Debug)]
pub struct Placement {
    pub layout: String,
    background: Vec<usize>,
}
impl Placement {
    pub fn from_environment() -> Option<Self> {
        let layout = std::env::var("RESTAI_BENCH_CPU_LAYOUT").ok()?;
        assert!(cfg!(target_os = "linux"), "strict placement requires Linux");
        assert!(matches!(layout.as_str(), "split" | "shared"));
        let bg = std::env::var("RESTAI_BENCH_BACKGROUND_CPUS").unwrap_or_else(|_| "1,2".into());
        let background: Vec<usize> = bg
            .split(',')
            .map(|v| v.parse().expect("background CPU number"))
            .collect();
        assert!(!background.is_empty() && background.iter().all(|n| matches!(n, 1 | 2)));
        assert!(background.windows(2).all(|w| w[0] < w[1]));
        Some(Self { layout, background })
    }
    pub fn bootstrap(&self) {
        guard(false);
        set_affinity(0, &[0, 1, 2, 3]);
    }
    fn background_mask(&self) -> &[usize] {
        if self.layout == "shared" {
            &[0]
        } else {
            &self.background
        }
    }
    fn expected(&self, tid: u32, upstream: u32, collector: u32) -> &[usize] {
        if tid == std::process::id() {
            &[0]
        } else if tid == upstream {
            &[3]
        } else if tid == collector {
            &[2]
        } else {
            self.background_mask()
        }
    }
    pub fn apply(&self, upstream: u32, collector: u32) -> Value {
        guard(true);
        for row in threads() {
            let tid = row["tid"].as_u64().unwrap() as u32;
            set_affinity(tid, self.expected(tid, upstream, collector));
        }
        let (rows, errors) = self.verify(upstream, collector);
        assert!(errors.is_empty(), "affinity setup failed: {errors:?}");
        json!({"layout":self.layout,"foreground_cpus":[0],"background_cpus":self.background_mask(),
            "upstream_cpus":[3],"collector_cpus":[2],"threads":rows,"guarded_thread_starts":guard_count(),
            "cpu_max":fs::read_to_string("/sys/fs/cgroup/cpu.max").ok(),
            "memory_max":fs::read_to_string("/sys/fs/cgroup/memory.max").ok(),
            "memory_swap_max":fs::read_to_string("/sys/fs/cgroup/memory.swap.max").ok()})
    }
    fn verify(&self, upstream: u32, collector: u32) -> (Vec<Value>, Vec<Value>) {
        let rows = threads();
        let errors = rows
            .iter()
            .filter(|row| {
                let tid = row["tid"].as_u64().unwrap() as u32;
                row["allowed"] != json!(self.expected(tid, upstream, collector))
            })
            .cloned()
            .collect();
        (rows, errors)
    }
    pub fn monitor(
        &self,
        upstream: u32,
        collector: u32,
        status: impl Fn() -> Value + Send + 'static,
    ) -> Monitor {
        let placement = self.clone();
        let (stop, rx) = mpsc::channel();
        let (ready, waiting) = mpsc::sync_channel(1);
        let handle = thread::Builder::new().name("bench-monitor".into()).spawn(move || {
            set_affinity(0, placement.background_mask());
            ready.send(()).unwrap();
            let started = Instant::now();
            let mut samples = Vec::new();
            let mut violations = Vec::new();
            loop {
                let (rows, errors) = placement.verify(upstream, collector);
                violations.extend(errors);
                samples.push(json!({"elapsed_s":started.elapsed().as_secs_f64(),"status":status(),
                    "rss_kib":rss_kib(),"thread_cpu_ns":rows.iter().map(|r| r["cpu_ns"].as_u64().unwrap_or(0)).sum::<u64>(),
                    "thread_count":rows.len(),"threads":rows}));
                if !matches!(rx.recv_timeout(Duration::from_millis(250)), Err(mpsc::RecvTimeoutError::Timeout)) { break; }
            }
            let (end, errors) = placement.verify(upstream, collector);
            violations.extend(errors);
            json!({"samples":samples,"affinity_violations":violations,"threads_end":end,"guarded_thread_starts":guard_count()})
        }).unwrap();
        waiting.recv().unwrap();
        Monitor { stop, handle }
    }
}
pub struct Monitor {
    stop: mpsc::Sender<()>,
    handle: thread::JoinHandle<Value>,
}
impl Monitor {
    pub fn finish(self) -> Value {
        let _ = self.stop.send(());
        self.handle.join().expect("resource monitor")
    }
}
fn guard(enable: bool) {
    #[cfg(target_os = "linux")]
    unsafe {
        let symbol = libc::dlsym(libc::RTLD_DEFAULT, c"restai_affinity_guard_arm".as_ptr());
        assert!(
            !symbol.is_null(),
            "CPU isolation requires LD_PRELOAD=observability_affinity_guard.so"
        );
        let arm: unsafe extern "C" fn(i32) -> i32 = std::mem::transmute(symbol);
        assert!(
            arm(i32::from(enable)) >= 0,
            "affinity guard has no matching environment"
        );
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = enable;
        panic!("strict CPU placement requires Linux");
    }
}
fn guard_count() -> u64 {
    #[cfg(target_os = "linux")]
    unsafe {
        let symbol = libc::dlsym(libc::RTLD_DEFAULT, c"restai_affinity_guard_count".as_ptr());
        assert!(!symbol.is_null());
        let count: unsafe extern "C" fn() -> libc::c_ulong = std::mem::transmute(symbol);
        return count() as u64;
    }
    #[cfg(not(target_os = "linux"))]
    {
        0
    }
}
pub fn current_tid() -> u32 {
    #[cfg(target_os = "linux")]
    {
        return fs::read_link("/proc/thread-self")
            .unwrap()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
    }
    #[cfg(not(target_os = "linux"))]
    {
        std::process::id()
    }
}
pub fn set_affinity(tid: u32, cpus: &[usize]) {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: cpu_set_t is initialized before the libc CPU_* helpers use it;
        // the pointer/length pair has exactly its native ABI representation.
        unsafe {
            let mut set: libc::cpu_set_t = std::mem::zeroed();
            for &cpu in cpus {
                assert!(cpu < libc::CPU_SETSIZE as usize);
                libc::CPU_SET(cpu, &mut set);
            }
            let rc = libc::sched_setaffinity(tid as libc::pid_t, std::mem::size_of_val(&set), &set);
            if rc != 0
                && tid != 0
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
            {
                return;
            }
            assert_eq!(
                rc,
                0,
                "sched_setaffinity tid={tid}: {}",
                std::io::Error::last_os_error()
            );
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (tid, cpus);
        panic!("strict CPU placement requires Linux");
    }
}
#[cfg(target_os = "linux")]
fn allowed(tid: u32) -> Option<Vec<usize>> {
    // A thread may exit between directory enumeration and this call.
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        if libc::sched_getaffinity(tid as libc::pid_t, std::mem::size_of_val(&set), &mut set) != 0 {
            return None;
        }
        Some(
            (0..libc::CPU_SETSIZE as usize)
                .filter(|&n| libc::CPU_ISSET(n, &set))
                .collect(),
        )
    }
}
pub fn threads() -> Vec<Value> {
    #[cfg(target_os = "linux")]
    {
        let mut rows = Vec::new();
        for entry in fs::read_dir("/proc/self/task").unwrap().flatten() {
            let Ok(tid) = entry.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            let Some(mask) = allowed(tid) else { continue };
            let Ok(stat) = fs::read_to_string(entry.path().join("schedstat")) else {
                continue;
            };
            let mut fields = stat.split_whitespace().map(|v| v.parse::<u64>().unwrap());
            rows.push(json!({"tid":tid,"name":fs::read_to_string(entry.path().join("comm")).ok().map(|s|s.trim().to_owned()),
                "allowed":mask,"cpu_ns":fields.next().unwrap(),"runqueue_wait_ns":fields.next().unwrap(),"timeslices":fields.next().unwrap()}));
        }
        rows.sort_by_key(|r| r["tid"].as_u64());
        rows
    }
    #[cfg(not(target_os = "linux"))]
    {
        Vec::new()
    }
}
pub fn rss_kib() -> Option<u64> {
    fs::read_to_string("/proc/self/status")
        .ok()?
        .lines()
        .find(|line| line.starts_with("VmRSS:"))?
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}
pub fn front_cpu_ns() -> u64 {
    #[cfg(target_os = "linux")]
    unsafe {
        let mut t: libc::timespec = std::mem::zeroed();
        assert_eq!(
            libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut t),
            0
        );
        return t.tv_sec as u64 * 1_000_000_000 + t.tv_nsec as u64;
    }
    #[cfg(not(target_os = "linux"))]
    {
        0
    }
}
pub struct CpuSample {
    process_ns: u64,
    threads: Vec<Value>,
    pub rss: Option<u64>,
}
impl CpuSample {
    pub fn capture() -> Self {
        #[cfg(target_os = "linux")]
        let process_ns = unsafe {
            let mut r: libc::rusage = std::mem::zeroed();
            assert_eq!(libc::getrusage(libc::RUSAGE_SELF, &mut r), 0);
            ((r.ru_utime.tv_sec + r.ru_stime.tv_sec) as u64) * 1_000_000_000
                + ((r.ru_utime.tv_usec + r.ru_stime.tv_usec) as u64) * 1000
        };
        #[cfg(not(target_os = "linux"))]
        let process_ns = 0;
        Self {
            process_ns,
            threads: threads(),
            rss: rss_kib(),
        }
    }
    pub fn report(
        self,
        after: Self,
        foreground_ns: u64,
        requests: usize,
        elapsed: f64,
        upstream: u32,
        collector: u32,
    ) -> Value {
        let delta = |tid: u32| -> u64 {
            let before = self
                .threads
                .iter()
                .find(|r| r["tid"] == tid)
                .and_then(|r| r["cpu_ns"].as_u64())
                .unwrap_or(0);
            let after = after
                .threads
                .iter()
                .find(|r| r["tid"] == tid)
                .and_then(|r| r["cpu_ns"].as_u64())
                .unwrap_or(before);
            after.saturating_sub(before)
        };
        json!({"foreground_cpu_ns":foreground_ns,"foreground_cpu_us_per_request":foreground_ns as f64/requests as f64/1000.,
            "foreground_cpu_utilization_pct":foreground_ns as f64/elapsed/1e7,
            "process_cpu_ns":after.process_ns.saturating_sub(self.process_ns),
            "process_cpu_cores":after.process_ns.saturating_sub(self.process_ns) as f64/elapsed/1e9,
            "upstream_cpu_ns":delta(upstream),"collector_cpu_ns":delta(collector),"rss_before_kib":self.rss,"rss_after_kib":after.rss,
            "threads_before":self.threads,"threads_after":after.threads})
    }
}
#[cfg(test)]
mod tests {
    #[test]
    #[cfg(target_os = "linux")]
    fn thread_clock_and_proc_accounting_work() {
        let before = super::front_cpu_ns();
        let sample = super::CpuSample::capture();
        let mut n = 0u64;
        for i in 0..100_000 {
            n = std::hint::black_box(n.wrapping_add(i));
        }
        assert!(super::front_cpu_ns() > before);
        assert!(sample.rss.is_some());
        assert!(
            super::threads()
                .iter()
                .any(|r| r["tid"] == std::process::id())
        );
    }
}
