/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Parent-side resource accounting for content processes.
//!
//! The monitor samples resident memory and CPU time for every registered
//! content process. It enforces a per-process memory cap, a profile-wide total
//! memory cap, and a profile-wide CPU token bucket. When a limit is exceeded it
//! reports the owning script event loop to the constellation, which terminates
//! the process fail-closed.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use background_hang_monitor_api::{
    HangAlert, HangAnnotation, MonitoredComponentId, MonitoredComponentType, ResourceLimitKind,
};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, bounded};
use servo_base::generic_channel::GenericSender;
use servo_base::id::ScriptEventLoopId;
use servo_config::pref;

const SAMPLE_INTERVAL: Duration = Duration::from_millis(200);
const ALERT_RETRY_INTERVAL: Duration = Duration::from_secs(2);

const DEFAULT_MEMORY_LIMIT_MB: u64 = 1024;
const DEFAULT_TOTAL_MEMORY_LIMIT_MB: u64 = 4096;
const DEFAULT_CPU_LIMIT_PERCENT: u64 = 200;
const DEFAULT_CPU_BURST_MS: u64 = 5000;
const DEFAULT_MAX_PROCESS_COUNT: u64 = 32;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ResourceLimits {
    pub(crate) max_process_memory_bytes: u64,
    pub(crate) max_total_memory_bytes: u64,
    pub(crate) cpu_limit_percent: u64,
    pub(crate) cpu_burst_ns: i128,
    pub(crate) max_process_count: usize,
}

impl ResourceLimits {
    pub(crate) fn from_prefs() -> Self {
        fn nonzero(value: u64, default: u64) -> u64 {
            if value == 0 { default } else { value }
        }

        let memory_mb = nonzero(
            pref!(content_process_memory_limit_mb),
            DEFAULT_MEMORY_LIMIT_MB,
        );
        let total_memory_mb = nonzero(
            pref!(content_process_total_memory_limit_mb),
            DEFAULT_TOTAL_MEMORY_LIMIT_MB,
        );
        let cpu_limit_percent = nonzero(
            pref!(content_process_cpu_limit_percent),
            DEFAULT_CPU_LIMIT_PERCENT,
        );
        let cpu_burst_ms = nonzero(pref!(content_process_cpu_burst_ms), DEFAULT_CPU_BURST_MS);
        let max_process_count = nonzero(
            pref!(content_process_max_count),
            DEFAULT_MAX_PROCESS_COUNT,
        );

        Self {
            max_process_memory_bytes: memory_mb.saturating_mul(1024 * 1024),
            max_total_memory_bytes: total_memory_mb.saturating_mul(1024 * 1024),
            cpu_limit_percent: cpu_limit_percent,
            cpu_burst_ns: i128::from(cpu_burst_ms).saturating_mul(1_000_000),
            max_process_count: usize::try_from(max_process_count).unwrap_or(usize::MAX),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ProcessSample {
    pub(crate) resident_bytes: u64,
    pub(crate) cpu_time_ns: u64,
}

struct MonitoredProcess {
    id: ScriptEventLoopId,
    pid: u32,
    last_cpu_time_ns: Option<u64>,
    last_sample_at: Option<Instant>,
    last_alert: Option<(Instant, ResourceLimitKind)>,
}

#[derive(Default)]
pub(crate) struct ResourceMonitorState {
    processes: Vec<MonitoredProcess>,
    last_tick: Option<Instant>,
    cpu_balance_ns: i128,
}

impl ResourceMonitorState {
    pub(crate) fn register(&mut self, id: ScriptEventLoopId, pid: u32) {
        if let Some(entry) = self.processes.iter_mut().find(|entry| entry.id == id) {
            if entry.pid != pid {
                entry.pid = pid;
                entry.last_cpu_time_ns = None;
                entry.last_sample_at = None;
                entry.last_alert = None;
            }
            return;
        }
        self.processes.push(MonitoredProcess {
            id,
            pid,
            last_cpu_time_ns: None,
            last_sample_at: None,
            last_alert: None,
        });
    }

    pub(crate) fn unregister(&mut self, id: ScriptEventLoopId) {
        self.processes.retain(|entry| entry.id != id);
    }

    fn pids(&self) -> Vec<u32> {
        self.processes.iter().map(|entry| entry.pid).collect()
    }

    fn is_alert_throttled(
        &self,
        id: ScriptEventLoopId,
        now: Instant,
        kind: ResourceLimitKind,
    ) -> bool {
        self.processes
            .iter()
            .find(|entry| entry.id == id)
            .and_then(|entry| entry.last_alert)
            .is_some_and(|(at, previous_kind)| {
                previous_kind == kind &&
                    now.saturating_duration_since(at) < ALERT_RETRY_INTERVAL
            })
    }

    fn mark_alert(
        &mut self,
        id: ScriptEventLoopId,
        now: Instant,
        kind: ResourceLimitKind,
    ) -> Option<(ScriptEventLoopId, ResourceLimitKind)> {
        if self.is_alert_throttled(id, now, kind) {
            return None;
        }
        let entry = self.processes.iter_mut().find(|entry| entry.id == id)?;
        entry.last_alert = Some((now, kind));
        Some((id, kind))
    }

    /// A memory alert terminates its victim; do not keep charging the global
    /// CPU bucket for CPU time that the terminating process consumed in this
    /// interval, while preserving debt from other processes.
    fn credit_terminated_process_cpu(
        &mut self,
        id: ScriptEventLoopId,
        cpu_deltas: &[(ScriptEventLoopId, i128)],
        limits: &ResourceLimits,
    ) {
        if let Some(&(_, delta)) = cpu_deltas.iter().find(|(entry_id, _)| *entry_id == id) {
            self.cpu_balance_ns = self
                .cpu_balance_ns
                .saturating_add(delta)
                .min(limits.cpu_burst_ns);
        }
    }

    /// Evaluates one set of sampled process resources. Samples for unknown or
    /// dead processes are ignored.
    pub(crate) fn evaluate(
        &mut self,
        now: Instant,
        samples: &[(u32, ProcessSample)],
        limits: &ResourceLimits,
    ) -> Option<(ScriptEventLoopId, ResourceLimitKind)> {
        let samples: HashMap<u32, ProcessSample> = samples.iter().copied().collect();

        let mut resident = Vec::new();
        let mut total_resident = 0u64;
        let mut cpu_deltas = Vec::new();
        let mut total_cpu_delta = 0i128;

        for entry in &mut self.processes {
            let Some(sample) = samples.get(&entry.pid).copied() else {
                continue;
            };
            total_resident = total_resident.saturating_add(sample.resident_bytes);
            resident.push((entry.id, sample.resident_bytes));

            let mut delta = 0u64;
            if let (Some(previous_cpu), Some(previous_at)) =
                (entry.last_cpu_time_ns, entry.last_sample_at)
                && now > previous_at
            {
                delta = sample.cpu_time_ns.saturating_sub(previous_cpu);
            }
            entry.last_cpu_time_ns = Some(sample.cpu_time_ns);
            entry.last_sample_at = Some(now);

            if delta > 0 {
                let delta = i128::from(delta);
                total_cpu_delta = total_cpu_delta.saturating_add(delta);
                cpu_deltas.push((entry.id, delta));
            }
        }

        // Always account CPU for this interval before handling memory alerts,
        // otherwise a memory alert would leave the CPU bucket stale and credit a
        // later interval for work already consumed.
        if let Some(previous_tick) = self.last_tick {
            let elapsed_ns = now.saturating_duration_since(previous_tick).as_nanos();
            let elapsed_ns = i128::try_from(elapsed_ns).unwrap_or(i128::MAX);
            let refill = elapsed_ns
                .saturating_mul(i128::from(limits.cpu_limit_percent))
                / 100;
            self.cpu_balance_ns = self
                .cpu_balance_ns
                .saturating_add(refill)
                .min(limits.cpu_burst_ns)
                .saturating_sub(total_cpu_delta);
        } else {
            self.cpu_balance_ns = limits.cpu_burst_ns.saturating_sub(total_cpu_delta);
        }
        self.last_tick = Some(now);

        if let Some(&(id, _)) = resident
            .iter()
            .filter(|(_, bytes)| *bytes > limits.max_process_memory_bytes)
            .max_by_key(|(_, bytes)| *bytes)
            && let Some(alert) = self.mark_alert(id, now, ResourceLimitKind::Memory)
        {
            self.credit_terminated_process_cpu(id, &cpu_deltas, limits);
            return Some(alert);
        }

        if total_resident > limits.max_total_memory_bytes &&
            let Some(&(id, _)) = resident.iter().max_by_key(|(_, bytes)| *bytes)
            && let Some(alert) = self.mark_alert(id, now, ResourceLimitKind::Memory)
        {
            self.credit_terminated_process_cpu(id, &cpu_deltas, limits);
            return Some(alert);
        }

        if self.cpu_balance_ns < 0 &&
            let Some(&(id, _)) = cpu_deltas
                .iter()
                .filter(|(id, _)| {
                    !self.is_alert_throttled(*id, now, ResourceLimitKind::Cpu)
                })
                .max_by_key(|(_, delta)| *delta)
        {
            self.cpu_balance_ns = 0;
            return self.mark_alert(id, now, ResourceLimitKind::Cpu);
        }

        None
    }
}

pub(super) struct ResourceMonitor {
    state: Arc<Mutex<ResourceMonitorState>>,
    stop_sender: Sender<()>,
    join_handle: Option<JoinHandle<()>>,
    active: bool,
}

impl ResourceMonitor {
    pub(super) fn start(alert_sender: GenericSender<HangAlert>) -> Self {
        if !resource_sampling_supported() {
            log::warn!(
                "Content process resource sampling is unsupported on this platform; external limits are required"
            );
        }
        let state = Arc::new(Mutex::new(ResourceMonitorState::default()));
        let (stop_sender, stop_receiver) = bounded(1);
        let thread_state = state.clone();
        let join_handle = match thread::Builder::new()
            .name("ContentProcessMonitor".to_owned())
            .spawn(move || resource_monitor_loop(thread_state, alert_sender, stop_receiver))
        {
            Ok(join_handle) => Some(join_handle),
            Err(error) => {
                log::error!("Failed to start content process resource monitor: {error}");
                None
            },
        };

        Self {
            state,
            stop_sender,
            active: join_handle.is_some(),
            join_handle,
        }
    }

    pub(super) fn register(&self, id: ScriptEventLoopId, pid: u32) {
        lock_state(&self.state).register(id, pid);
    }

    pub(super) fn unregister(&self, id: ScriptEventLoopId) {
        lock_state(&self.state).unregister(id);
    }

    pub(super) fn is_active(&self) -> bool {
        self.active &&
            self.join_handle
                .as_ref()
                .is_some_and(|join_handle| !join_handle.is_finished())
    }
}

impl Drop for ResourceMonitor {
    fn drop(&mut self) {
        let _ = self.stop_sender.send(());
        if let Some(join_handle) = self.join_handle.take() {
            let _ = join_handle.join();
        }
    }
}

fn lock_state(state: &Mutex<ResourceMonitorState>) -> std::sync::MutexGuard<'_, ResourceMonitorState> {
    state.lock().unwrap_or_else(|error| error.into_inner())
}

fn resource_monitor_loop(
    state: Arc<Mutex<ResourceMonitorState>>,
    alert_sender: GenericSender<HangAlert>,
    stop_receiver: Receiver<()>,
) {
    loop {
        match stop_receiver.recv_timeout(SAMPLE_INTERVAL) {
            Ok(()) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {},
        }

        let pids = lock_state(&state).pids();
        if pids.is_empty() {
            continue;
        }
        let samples: Vec<(u32, ProcessSample)> = pids
            .into_iter()
            .filter_map(|pid| sample_process(pid).map(|sample| (pid, sample)))
            .collect();
        if samples.is_empty() {
            continue;
        }

        let limits = ResourceLimits::from_prefs();
        let now = Instant::now();
        let alert = lock_state(&state).evaluate(now, &samples, &limits);
        let Some((event_loop_id, kind)) = alert else {
            continue;
        };

        let alert = HangAlert::Permanent(
            MonitoredComponentId(event_loop_id, MonitoredComponentType::Script),
            HangAnnotation::ResourceLimit(kind),
            None,
        );
        if alert_sender.send(alert).is_err() {
            break;
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
#[expect(unsafe_code)]
fn sample_process(pid: u32) -> Option<ProcessSample> {
    use std::fs;

    let statm = fs::read_to_string(format!("/proc/{pid}/statm")).ok()?;
    let resident_pages = statm.split_whitespace().nth(1)?.parse::<u64>().ok()?;
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if page_size <= 0 {
        return None;
    }
    let resident_bytes = resident_pages.saturating_mul(page_size as u64);

    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after_comm = stat.rsplit_once(')')?.1;
    let fields: Vec<&str> = after_comm.split_whitespace().collect();
    // Field 3 (state) is fields[0], so utime (14) and stime (15) are 11 and 12.
    let utime = fields.get(11)?.parse::<u64>().ok()?;
    let stime = fields.get(12)?.parse::<u64>().ok()?;
    let clock_ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if clock_ticks <= 0 {
        return None;
    }
    let ticks = utime.saturating_add(stime);
    let cpu_time_ns = ticks.saturating_mul(1_000_000_000) / (clock_ticks as u64);

    Some(ProcessSample {
        resident_bytes,
        cpu_time_ns,
    })
}

#[cfg(target_os = "macos")]
#[expect(unsafe_code)]
fn sample_process(pid: u32) -> Option<ProcessSample> {
    let mut info: libc::rusage_info_v4 = unsafe { std::mem::zeroed() };
    let result = unsafe {
        libc::proc_pid_rusage(
            pid as libc::c_int,
            libc::RUSAGE_INFO_V4,
            std::ptr::from_mut(&mut info).cast(),
        )
    };
    if result != 0 {
        return None;
    }
    Some(ProcessSample {
        resident_bytes: info.ri_phys_footprint,
        cpu_time_ns: info.ri_user_time.saturating_add(info.ri_system_time),
    })
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
fn sample_process(_pid: u32) -> Option<ProcessSample> {
    None
}

/// Returns whether the platform sampler is available on this build.
pub(crate) fn resource_sampling_supported() -> bool {
    cfg!(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits() -> ResourceLimits {
        ResourceLimits {
            max_process_memory_bytes: 1024 * 1024,
            max_total_memory_bytes: 4 * 1024 * 1024,
            cpu_limit_percent: 100,
            cpu_burst_ns: 2_000_000_000,
            max_process_count: 8,
        }
    }

    #[test]
    fn per_process_memory_limit_triggers_memory_alert() {
        let id = ScriptEventLoopId::new();
        let mut state = ResourceMonitorState::default();
        state.register(id, 10);
        let sample = ProcessSample {
            resident_bytes: 2 * 1024 * 1024,
            cpu_time_ns: 0,
        };
        let now = Instant::now();
        assert_eq!(
            state.evaluate(now, &[(10, sample)], &limits()),
            Some((id, ResourceLimitKind::Memory))
        );
    }

    #[test]
    fn total_memory_limit_kills_largest_process() {
        let small = ScriptEventLoopId::new();
        let large = ScriptEventLoopId::new();
        let mut state = ResourceMonitorState::default();
        state.register(small, 10);
        state.register(large, 20);
        let sample_small = ProcessSample {
            resident_bytes: 1024 * 1024,
            cpu_time_ns: 0,
        };
        let sample_large = ProcessSample {
            resident_bytes: 2 * 1024 * 1024,
            cpu_time_ns: 0,
        };
        let mut test_limits = limits();
        test_limits.max_total_memory_bytes = 2 * 1024 * 1024;
        let now = Instant::now();
        assert_eq!(
            state.evaluate(
                now,
                &[(10, sample_small), (20, sample_large)],
                &test_limits
            ),
            Some((large, ResourceLimitKind::Memory))
        );
    }

    #[test]
    fn cpu_budget_debt_triggers_cpu_alert_and_throttles_retries() {
        let id = ScriptEventLoopId::new();
        let mut state = ResourceMonitorState::default();
        state.register(id, 10);
        let start = Instant::now();
        let first = ProcessSample {
            resident_bytes: 1024,
            cpu_time_ns: 0,
        };
        assert_eq!(
            state.evaluate(start, &[(10, first)], &limits()),
            None
        );
        let second = ProcessSample {
            resident_bytes: 1024,
            cpu_time_ns: 5_000_000_000,
        };
        let now = start + Duration::from_secs(1);
        assert_eq!(
            state.evaluate(now, &[(10, second)], &limits()),
            Some((id, ResourceLimitKind::Cpu))
        );
        let third = ProcessSample {
            resident_bytes: 1024,
            cpu_time_ns: 10_000_000_000,
        };
        // Within the retry window, the alert is throttled.
        assert_eq!(
            state.evaluate(
                now + Duration::from_millis(200),
                &[(10, third)],
                &limits()
            ),
            None
        );
    }

    #[test]
    fn memory_alert_credits_only_terminated_process_cpu() {
        let victim = ScriptEventLoopId::new();
        let sibling = ScriptEventLoopId::new();
        let mut state = ResourceMonitorState::default();
        state.register(victim, 10);
        state.register(sibling, 20);
        let start = Instant::now();
        let first = ProcessSample {
            resident_bytes: 1024,
            cpu_time_ns: 0,
        };
        assert_eq!(
            state.evaluate(start, &[(10, first), (20, first)], &limits()),
            None
        );

        let victim_sample = ProcessSample {
            resident_bytes: 2 * 1024 * 1024,
            cpu_time_ns: 1_000_000_000,
        };
        let sibling_sample = ProcessSample {
            resident_bytes: 1024,
            cpu_time_ns: 4_000_000_000,
        };
        let now = start + Duration::from_secs(1);
        assert_eq!(
            state.evaluate(now, &[(10, victim_sample), (20, sibling_sample)], &limits()),
            Some((victim, ResourceLimitKind::Memory))
        );
        // The victim's own CPU is credited back, but the sibling's over-budget
        // CPU keeps the shared bucket in debt for the next interval.
        assert!(state.cpu_balance_ns < 0);
    }

    #[test]
    fn different_alert_kind_is_not_throttled() {
        let id = ScriptEventLoopId::new();
        let mut state = ResourceMonitorState::default();
        state.register(id, 10);
        let now = Instant::now();
        assert!(state.mark_alert(id, now, ResourceLimitKind::Memory).is_some());
        assert!(
            state
                .mark_alert(id, now + Duration::from_millis(100), ResourceLimitKind::Memory)
                .is_none()
        );
        assert!(
            state
                .mark_alert(id, now + Duration::from_millis(100), ResourceLimitKind::Cpu)
                .is_some()
        );
    }

    #[test]
    fn reregistering_new_pid_resets_sample_and_alert_state() {
        let id = ScriptEventLoopId::new();
        let mut state = ResourceMonitorState::default();
        state.register(id, 10);
        let now = Instant::now();
        assert!(state.mark_alert(id, now, ResourceLimitKind::Memory).is_some());
        state.register(id, 20);
        let entry = state
            .processes
            .iter()
            .find(|entry| entry.id == id)
            .expect("registered entry");
        assert_eq!(entry.pid, 20);
        assert!(entry.last_cpu_time_ns.is_none());
        assert!(entry.last_sample_at.is_none());
        assert!(entry.last_alert.is_none());
    }

    #[test]
    fn unregistered_process_is_not_monitored() {
        let id = ScriptEventLoopId::new();
        let mut state = ResourceMonitorState::default();
        state.register(id, 10);
        state.unregister(id);
        let sample = ProcessSample {
            resident_bytes: u64::MAX,
            cpu_time_ns: u64::MAX,
        };
        assert_eq!(
            state.evaluate(Instant::now(), &[(10, sample)], &limits()),
            None
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn platform_sampler_reads_current_process_usage() {
        let sample = sample_process(std::process::id()).expect("sample current process");
        assert!(sample.resident_bytes > 0);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn platform_sampler_reads_child_process_usage() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn child process");
        let sample = sample_process(child.id()).expect("sample child process");
        let _ = child.kill();
        let _ = child.wait();
        assert!(sample.resident_bytes > 0);
    }

    #[test]
    fn default_limits_are_bounded_and_constructible() {
        let limits = ResourceLimits::from_prefs();
        assert!(limits.max_process_memory_bytes > 0);
        assert!(limits.max_total_memory_bytes >= limits.max_process_memory_bytes);
        assert!(limits.cpu_limit_percent > 0);
        assert!(limits.cpu_burst_ns > 0);
        assert!(limits.max_process_count > 0);
    }

    #[test]
    fn platform_support_matches_platform() {
        assert_eq!(
            resource_sampling_supported(),
            cfg!(any(target_os = "linux", target_os = "macos"))
        );
    }
}
