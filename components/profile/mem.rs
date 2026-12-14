/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Memory profiling functions.

use std::borrow::ToOwned;
use std::collections::HashMap;
use std::fs::File;
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::Select;
use profile_traits::mem::{
    MemoryReport, MemoryReportResult, ProfilerChan, ProfilerMsg, Report, ReportScope, Reporter,
    ReportsChan,
};
use servo_base::generic_channel::{self, GenericCallback, GenericReceiver, RoutedReceiver};

use crate::system_reporter;

const LOG_FILE_VAR: &str = "UNTRACKED_LOG_FILE";

pub struct Profiler {
    // The browser control port is always first. Closing a content port drops its reporters.
    ports: Vec<ReporterPort>,
}

struct ReporterPort {
    receiver: RoutedReceiver<ProfilerMsg>,
    reporters: HashMap<String, Reporter>,
    scope: ReportScope,
}

impl ReporterPort {
    fn new(receiver: GenericReceiver<ProfilerMsg>, scope: ReportScope) -> Self {
        Self {
            receiver: receiver.route_preserving_errors(),
            reporters: HashMap::new(),
            scope,
        }
    }
}

impl Profiler {
    pub fn create() -> ProfilerChan {
        let (chan, port) = generic_channel::channel().unwrap();

        if servo_allocator::is_tracking_unmeasured() && std::env::var(LOG_FILE_VAR).is_err() {
            eprintln!("Allocation tracking is enabled but {LOG_FILE_VAR} is unset.");
            servo_allocator::disable_unmeasured_tracking();
        }

        // Always spawn the memory profiler. If there is no timer thread it won't receive regular
        // `Print` events, but it will still receive the other events.
        thread::Builder::new()
            .name("MemoryProfiler".to_owned())
            .spawn(move || {
                let mut mem_profiler = Profiler::new(port);
                mem_profiler.start();
            })
            .expect("Thread spawning failed");

        let mem_profiler_chan = ProfilerChan(chan);

        // Register the system memory reporter, which will run on its own thread. It never needs to
        // be unregistered, because as long as the memory profiler is running the system memory
        // reporter can make measurements.
        let callback = GenericCallback::new(|message| {
            if let Ok(request) = message {
                system_reporter::collect_reports(request);
            }
        })
        .expect("Could not create system reporter callback");
        mem_profiler_chan.send(ProfilerMsg::RegisterReporter(
            "system-main".to_owned(),
            Reporter(callback),
        ));

        mem_profiler_chan
    }

    pub fn new(port: GenericReceiver<ProfilerMsg>) -> Profiler {
        Profiler {
            ports: vec![ReporterPort::new(port, ReportScope::Browser)],
        }
    }

    pub fn start(&mut self) {
        loop {
            let (index, message) = {
                let mut select = Select::new();
                for port in &self.ports {
                    select.recv(&port.receiver);
                }
                let operation = select.select();
                let index = operation.index();
                (index, operation.recv(&self.ports[index].receiver))
            };
            match message {
                Ok(Ok(msg)) => {
                    if !self.handle_msg(index, msg) {
                        break;
                    }
                },
                Ok(Err(_)) => {},
                Err(_) if index == 0 => break,
                Err(_) => {
                    self.ports.swap_remove(index);
                },
            }
        }
    }

    fn handle_msg(&mut self, index: usize, msg: ProfilerMsg) -> bool {
        match msg {
            ProfilerMsg::RegisterReporter(name, reporter) => {
                let reporters = &mut self.ports[index].reporters;
                if index == 0 || (name.len() <= 1024 && reporters.len() < 1024) {
                    reporters.entry(name).or_insert(reporter);
                }
                true
            },

            ProfilerMsg::UnregisterReporter(name) => {
                self.ports[index].reporters.remove(&name);
                true
            },

            _ if index != 0 => true,
            ProfilerMsg::AttachReporters {
                receiver,
                is_private,
            } => {
                self.ports.push(ReporterPort::new(
                    receiver,
                    ReportScope::Profile { is_private },
                ));
                true
            },
            ProfilerMsg::Report(scope, sender) => {
                let main_pid = std::process::id();

                let reports = self.collect_reports(scope, Duration::from_secs(5));
                // Turn the pid -> reports map into a vector and add the
                // hint to find the main process.
                let results: Vec<MemoryReport> = reports
                    .into_iter()
                    .map(|(pid, reports)| MemoryReport {
                        pid,
                        reports,
                        is_main_process: pid == main_pid,
                    })
                    .collect();
                let _ = sender.send(MemoryReportResult { results });

                if scope == ReportScope::Browser &&
                    let Ok(value) = std::env::var(LOG_FILE_VAR)
                {
                    match File::create(&value) {
                        Ok(file) => {
                            servo_allocator::dump_unmeasured(file);
                        },
                        Err(error) => {
                            log::error!("Error creating log file: {error:?}");
                        },
                    }
                }
                true
            },
            ProfilerMsg::Exit => false,
        }
    }

    /// Returns a map of pid -> reports
    fn collect_reports(&self, scope: ReportScope, timeout: Duration) -> HashMap<u32, Vec<Report>> {
        let mut result = HashMap::new();

        // Give all processes the same reporting window. A reporter that has
        // stopped responding must not prevent the other processes from reporting.
        let deadline = Instant::now() + timeout;
        let mut replies = Vec::new();
        for reporter in self
            .ports
            .iter()
            .filter(|port| scope == ReportScope::Browser || port.scope == scope)
            .flat_map(|port| port.reporters.values())
        {
            if let Some((chan, port)) = generic_channel::channel() {
                reporter.collect_reports(ReportsChan(chan));
                replies.push(port);
            }
        }
        for port in replies {
            if let Ok(mut reports) =
                port.try_recv_timeout(deadline.saturating_duration_since(Instant::now()))
            {
                result
                    .entry(reports.pid)
                    .or_insert(vec![])
                    .append(&mut reports.reports);
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use profile_traits::mem::{ProcessReports, ReporterRequest};

    use super::*;

    fn reporter(pid: u32) -> Reporter {
        Reporter(
            GenericCallback::<ReporterRequest>::new(move |request| {
                if let Ok(request) = request {
                    request.reports_channel.send(ProcessReports {
                        pid,
                        reports: Vec::new(),
                    });
                }
            })
            .unwrap(),
        )
    }

    #[test]
    fn reporter_names_and_control_are_scoped_to_their_port() {
        let (_control, receiver) = generic_channel::channel().unwrap();
        let mut profiler = Profiler::new(receiver);
        let (_content, receiver) = generic_channel::channel().unwrap();
        assert!(profiler.handle_msg(
            0,
            ProfilerMsg::AttachReporters {
                receiver,
                is_private: false
            }
        ));
        for (index, pid) in [(0, 1), (1, 2), (1, 3)] {
            profiler.handle_msg(
                index,
                ProfilerMsg::RegisterReporter("shared".into(), reporter(pid)),
            );
        }
        let reports = profiler.collect_reports(ReportScope::Browser, Duration::from_secs(1));
        assert_eq!(reports.len(), 2);
        assert!(reports.contains_key(&1) && reports.contains_key(&2));
        profiler.handle_msg(1, ProfilerMsg::UnregisterReporter("shared".into()));
        profiler.handle_msg(1, ProfilerMsg::UnregisterReporter("shared".into()));
        assert!(profiler.ports[0].reporters.contains_key("shared"));
        assert!(profiler.ports[1].reporters.is_empty());
        let (_sender, receiver) = generic_channel::channel().unwrap();
        profiler.handle_msg(
            1,
            ProfilerMsg::AttachReporters {
                receiver,
                is_private: true,
            },
        );
        assert_eq!(profiler.ports.len(), 2);
        let (callback, reply) = GenericCallback::new_blocking().unwrap();
        profiler.handle_msg(1, ProfilerMsg::Report(ReportScope::Browser, callback));
        assert!(reply.recv().is_err());
        assert!(profiler.handle_msg(1, ProfilerMsg::Exit));
        assert!(!profiler.handle_msg(0, ProfilerMsg::Exit));
    }

    #[test]
    fn profile_reports_exclude_shared_and_other_profile_sources() {
        let (_sender, receiver) = generic_channel::channel().unwrap();
        let mut profiler = Profiler::new(receiver);
        let mut senders = Vec::new();
        for is_private in [false, true] {
            let (sender, receiver) = generic_channel::channel().unwrap();
            profiler.handle_msg(
                0,
                ProfilerMsg::AttachReporters {
                    receiver,
                    is_private,
                },
            );
            senders.push(sender);
        }
        for index in 0..3 {
            profiler.handle_msg(
                index,
                ProfilerMsg::RegisterReporter("usage".into(), reporter(index as u32)),
            );
        }
        for (scope, expected) in [
            (ReportScope::Browser, vec![0, 1, 2]),
            (ReportScope::Profile { is_private: false }, vec![1]),
            (ReportScope::Profile { is_private: true }, vec![2]),
        ] {
            let (callback, reply) = GenericCallback::new_blocking().unwrap();
            profiler.handle_msg(0, ProfilerMsg::Report(scope, callback));
            let mut pids: Vec<_> = reply
                .try_recv_timeout(Duration::from_secs(1))
                .unwrap_or_else(|_| panic!("Missing response for {scope:?}"))
                .results
                .into_iter()
                .map(|result| result.pid)
                .collect();
            pids.sort_unstable();
            assert_eq!(pids, expected);
        }
    }

    #[test]
    fn late_report_preserves_ready_reports_and_can_finish_after_collection() {
        let (_sender, receiver) = generic_channel::channel().unwrap();
        let mut profiler = Profiler::new(receiver);
        let (pending, late) = crossbeam_channel::unbounded();
        let delayed = GenericCallback::<ReporterRequest>::new(move |request| {
            if let Ok(request) = request {
                pending.send(request.reports_channel).unwrap();
            }
        })
        .unwrap();
        profiler.handle_msg(
            0,
            ProfilerMsg::RegisterReporter("pending".into(), Reporter(delayed)),
        );
        profiler.handle_msg(
            0,
            ProfilerMsg::RegisterReporter("ready".into(), reporter(7)),
        );
        let reports = profiler.collect_reports(ReportScope::Browser, Duration::from_millis(100));
        assert_eq!(reports.len(), 1);
        assert!(reports.contains_key(&7));
        late.recv_timeout(Duration::from_secs(1))
            .unwrap()
            .send(ProcessReports::new(Vec::new()));
    }
}
