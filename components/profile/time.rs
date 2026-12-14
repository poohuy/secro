/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Timing functions.

use std::borrow::ToOwned;
use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{self, Write};
use std::thread;

use profile_traits::time::{
    ProfilerCategory, ProfilerChan, ProfilerData, ProfilerMsg, TimerMetadata,
    TimerMetadataFrameType, TimerMetadataReflowType,
};
use servo_base::cross_process_instant::CrossProcessInstant;
use servo_base::generic_channel::{self, GenericReceiver, RoutedReceiver};
use servo_config::opts::OutputOptions;
use time::Duration;

use crate::trace_dump::TraceDump;

pub trait Formattable {
    fn format(&self, output: &Option<OutputOptions>) -> String;
}

impl Formattable for Option<TimerMetadata> {
    fn format(&self, output: &Option<OutputOptions>) -> String {
        match *self {
            // TODO(cgaebel): Center-align in the format strings as soon as rustc supports it.
            Some(ref meta) => {
                let url = &*meta.url;
                match *output {
                    Some(OutputOptions::FileName(_)) => {
                        /* The profiling output is a CSV file */
                        let incremental = match meta.incremental {
                            TimerMetadataReflowType::Incremental => "yes",
                            TimerMetadataReflowType::FirstReflow => "no",
                        };
                        let iframe = match meta.iframe {
                            TimerMetadataFrameType::RootWindow => "yes",
                            TimerMetadataFrameType::IFrame => "no",
                        };
                        format!(" {}\t{}\t{}", incremental, iframe, url)
                    },
                    _ => {
                        /* The profiling output is the terminal */
                        let incremental = match meta.incremental {
                            TimerMetadataReflowType::Incremental => "    yes",
                            TimerMetadataReflowType::FirstReflow => "    no ",
                        };
                        let iframe = match meta.iframe {
                            TimerMetadataFrameType::RootWindow => "  yes",
                            TimerMetadataFrameType::IFrame => "  no ",
                        };
                        format!(" {:14} {:9} {:30.30}", incremental, iframe, url)
                    },
                }
            },
            None => match *output {
                Some(OutputOptions::FileName(_)) => {
                    format!(" {}\t{}\t{}", "    N/A", "  N/A", "             N/A")
                },
                _ => format!(" {:14} {:9} {:30}", "    N/A", "  N/A", "             N/A"),
            },
        }
    }
}

fn profile_origin(raw: &str) -> String {
    if raw.len() <= 8192 &&
        let Ok(url) = url::Url::parse(raw) &&
        matches!(url.scheme(), "http" | "https")
    {
        let origin = url.origin().ascii_serialization();
        if origin.len() <= 512 {
            return origin;
        }
    }
    "opaque".to_owned()
}

type ProfilerBuckets = BTreeMap<(ProfilerCategory, Option<TimerMetadata>), Vec<Duration>>;
const MAX_CONTENT_SAMPLES: usize = 100_000;

// back end of the profiler that handles data aggregation and performance metrics
pub struct Profiler {
    control: RoutedReceiver<ProfilerMsg>,
    content_samples: usize,
    buckets: ProfilerBuckets,
    output: Option<OutputOptions>,
    pub last_msg: Option<ProfilerMsg>,
    trace: Option<TraceDump>,
    blocked_layout_queries: HashMap<String, u32>,
}

impl Profiler {
    pub fn create(output: &Option<OutputOptions>, file_path: Option<String>) -> ProfilerChan {
        Self::create_with_reporter(output, file_path).0
    }

    /// The embedder owns the control port. Public content can submit measurements on the other port.
    pub fn create_with_reporter(
        output: &Option<OutputOptions>,
        file_path: Option<String>,
    ) -> (ProfilerChan, ProfilerChan) {
        if output.is_none() && file_path.is_none() {
            return (ProfilerChan(None), ProfilerChan(None));
        }
        let (control, port) = generic_channel::channel().unwrap();
        let (content, content_port) = generic_channel::channel().unwrap();
        let output_option = output.clone();
        thread::Builder::new()
            .name("TimeProfiler".to_owned())
            .spawn(move || {
                let trace = file_path.and_then(|path| TraceDump::new(path).ok());
                Profiler::new(port, trace, output_option)
                    .start_with_reporter(content_port.route_preserving_errors());
            })
            .expect("Thread spawning failed");
        if let Some(OutputOptions::Stdout(period)) = output &&
            let Ok(interval) = std::time::Duration::try_from_secs_f64(*period) &&
            !interval.is_zero()
        {
            let timer = control.clone();
            thread::Builder::new()
                .name("TimeProfTimer".to_owned())
                .spawn(move || {
                    loop {
                        thread::sleep(interval);
                        if timer.send(ProfilerMsg::Print).is_err() {
                            break;
                        }
                    }
                })
                .expect("Thread spawning failed");
        }
        (ProfilerChan(Some(control)), ProfilerChan(Some(content)))
    }

    pub fn new(
        port: GenericReceiver<ProfilerMsg>,
        trace: Option<TraceDump>,
        output: Option<OutputOptions>,
    ) -> Profiler {
        Profiler {
            control: port.route_preserving_errors(),
            content_samples: 0,
            buckets: BTreeMap::new(),
            output,
            last_msg: None,
            trace,
            blocked_layout_queries: HashMap::new(),
        }
    }

    pub fn start(&mut self) {
        self.start_with_reporter(crossbeam_channel::never());
    }

    fn start_with_reporter(&mut self, mut content: RoutedReceiver<ProfilerMsg>) {
        loop {
            crossbeam_channel::select_biased! {
                recv(self.control) -> message => match message {
                    Ok(Ok(message)) => {
                        if matches!(message, ProfilerMsg::Get(..) | ProfilerMsg::Print | ProfilerMsg::Exit(_)) {
                            // Include already queued samples. Incoming traffic cannot extend this snapshot.
                            for sample in content.try_iter().take(content.len().min(MAX_CONTENT_SAMPLES)).flatten() {
                                self.record_content_sample(sample);
                            }
                        }
                        if !self.handle_msg(message) { break; }
                    },
                    Ok(Err(_)) => {},
                    Err(_) => break,
                },
                recv(content) -> message => match message {
                    Ok(Ok(message)) => self.record_content_sample(message),
                    Ok(Err(_)) => {},
                    Err(_) => content = crossbeam_channel::never(),
                },
            }
        }
    }

    fn record_content_sample(&mut self, msg: ProfilerMsg) {
        if self.content_samples >= MAX_CONTENT_SAMPLES {
            return;
        }
        let msg = match msg {
            ProfilerMsg::Time((category, mut metadata), (start, end)) => {
                if end < start || end > CrossProcessInstant::now() {
                    return;
                }
                if let Some(metadata) = &mut metadata {
                    metadata.url = profile_origin(&metadata.url);
                }
                ProfilerMsg::Time((category, metadata), (start, end))
            },
            ProfilerMsg::BlockedLayoutQuery(url) => {
                ProfilerMsg::BlockedLayoutQuery(profile_origin(&url))
            },
            _ => return,
        };
        self.content_samples += 1;
        self.handle_msg(msg);
        if self.content_samples == MAX_CONTENT_SAMPLES {
            log::warn!("Content timing sample limit reached for this profiling session");
        }
    }

    fn find_or_insert(&mut self, k: (ProfilerCategory, Option<TimerMetadata>), duration: Duration) {
        self.buckets.entry(k).or_default().push(duration);
    }

    fn handle_msg(&mut self, msg: ProfilerMsg) -> bool {
        match msg.clone() {
            ProfilerMsg::Time(category_and_metadata, (start_time, end_time)) => {
                if let Some(ref mut trace) = self.trace &&
                    let Err(error) =
                        trace.write_one(&category_and_metadata, start_time, end_time)
                {
                    log::warn!("Could not write the profiling trace: {:?}", error.kind());
                    self.trace = None;
                }
                self.find_or_insert(category_and_metadata, end_time - start_time);
            },
            ProfilerMsg::Print => {
                if let Some(ProfilerMsg::Time(..)) = self.last_msg {
                    // only print if more data has arrived since the last printout
                    self.print_buckets();
                }
            },
            ProfilerMsg::Get(k, sender) => {
                let vec_option = self.buckets.get(&k);
                let _ = sender.send(vec_option.map_or(ProfilerData::NoRecords, |values| {
                    ProfilerData::Record(values.to_vec())
                }));
            },
            ProfilerMsg::BlockedLayoutQuery(url) => {
                let count = self.blocked_layout_queries.entry(url).or_insert(0);
                *count = count.saturating_add(1);
            },
            ProfilerMsg::Exit(chan) => {
                self.print_buckets();
                drop(self.trace.take());
                let _ = chan.send(());
                return false;
            },
        };
        self.last_msg = Some(msg);
        true
    }

    /// Get tuple (mean, median, min, max) for profiler statistics.
    pub fn get_statistics(data: &[Duration]) -> (Duration, Duration, Duration, Duration) {
        debug_assert!(
            data.windows(2).all(|window| window[0] <= window[1]),
            "Data must be sorted"
        );

        let data_len = data.len();
        debug_assert!(data_len > 0);
        let (mean, median, min, max) = (
            data.iter().sum::<Duration>() / data_len as u32,
            data[data_len / 2],
            data[0],
            data[data_len - 1],
        );
        (mean, median, min, max)
    }

    fn print_buckets(&mut self) {
        if let Err(error) = self.write_buckets() {
            log::warn!("Could not write timing statistics: {:?}", error.kind());
        }
    }

    fn write_buckets(&mut self) -> io::Result<()> {
        match self.output {
            Some(OutputOptions::FileName(ref filename)) => {
                let mut file = File::create(filename)?;
                writeln!(
                    file,
                    "_category_\t_incremental?_\t_iframe?_\t_url_\t_mean (ms)_\t\
                     _median (ms)_\t_min (ms)_\t_max (ms)_\t_events_"
                )?;
                for ((category, meta), ref mut data) in &mut self.buckets {
                    if !data.windows(2).all(|pair| pair[0] <= pair[1]) {
                        data.sort_by(|a, b| a.partial_cmp(b).expect("No NaN values in profiles"));
                    }
                    let data_len = data.len();
                    if data_len > 0 {
                        let (mean, median, min, max) = Self::get_statistics(data);
                        writeln!(
                            file,
                            "{}\t{}\t{:15.4}\t{:15.4}\t{:15.4}\t{:15.4}\t{:15}",
                            category.variant_name(),
                            meta.format(&self.output),
                            mean.as_seconds_f64() * 1000.,
                            median.as_seconds_f64() * 1000.,
                            min.as_seconds_f64() * 1000.,
                            max.as_seconds_f64() * 1000.,
                            data_len
                        )?;
                    }
                }

                writeln!(file, "_url\t_blocked layout queries_")?;
                for (url, count) in &self.blocked_layout_queries {
                    writeln!(file, "{}\t{}", url, count)?;
                }
            },
            Some(OutputOptions::Stdout(_)) => {
                let stdout = io::stdout();
                let mut lock = stdout.lock();

                writeln!(
                    &mut lock,
                    "{:35} {:14} {:9} {:30} {:15} {:15} {:-15} {:-15} {:-15}",
                    "_category_",
                    "_incremental?_",
                    "_iframe?_",
                    "            _url_",
                    "    _mean (ms)_",
                    "  _median (ms)_",
                    "     _min (ms)_",
                    "     _max (ms)_",
                    "      _events_"
                )?;
                for ((category, meta), ref mut data) in &mut self.buckets {
                    data.sort_by(|a, b| a.partial_cmp(b).expect("No NaN values in profiles"));
                    let data_len = data.len();
                    if data_len > 0 {
                        let (mean, median, min, max) = Self::get_statistics(data);
                        writeln!(
                            &mut lock,
                            "{:-35}{} {:15.4} {:15.4} {:15.4} {:15.4} {:15}",
                            category.variant_name(),
                            meta.format(&self.output),
                            mean.as_seconds_f64() * 1000.,
                            median.as_seconds_f64() * 1000.,
                            min.as_seconds_f64() * 1000.,
                            max.as_seconds_f64() * 1000.,
                            data_len
                        )?;
                    }
                }
                writeln!(&mut lock)?;

                writeln!(&mut lock, "_url_\t_blocked layout queries_")?;
                for (url, count) in &self.blocked_layout_queries {
                    writeln!(&mut lock, "{}\t{}", url, count)?;
                }
                writeln!(&mut lock)?;
            },
            None => { /* Do nothing if no output option has been set */ },
        };
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_control_can_read_or_stop_timing_and_content_labels_use_origins() {
        let (controller, input) = generic_channel::channel().unwrap();
        let (reporter, reports) = generic_channel::channel().unwrap();
        let handle = thread::spawn(move || {
            Profiler::new(input, None, None).start_with_reporter(reports.route_preserving_errors());
        });
        let now = CrossProcessInstant::now();
        let mut metadata = TimerMetadata {
            url: "https://reader:secret@example.test/page?session=one#section".to_owned(),
            iframe: TimerMetadataFrameType::RootWindow,
            incremental: TimerMetadataReflowType::FirstReflow,
        };
        let category = ProfilerCategory::Layout;
        reporter
            .send(ProfilerMsg::Time(
                (category, Some(metadata.clone())),
                (now, now),
            ))
            .unwrap();
        metadata.url = "https://example.test".to_owned();
        let key = (category, Some(metadata));
        let (sender, reply) = generic_channel::channel().unwrap();
        reporter
            .send(ProfilerMsg::Get(key.clone(), sender))
            .unwrap();
        assert!(matches!(
            reply.try_recv_timeout(std::time::Duration::from_secs(2)),
            Err(generic_channel::TryReceiveError::ReceiveError(
                generic_channel::ReceiveError::Disconnected
            ))
        ));
        let (sender, reply) = generic_channel::channel().unwrap();
        reporter.send(ProfilerMsg::Exit(sender)).unwrap();
        assert!(matches!(
            reply.try_recv_timeout(std::time::Duration::from_secs(2)),
            Err(generic_channel::TryReceiveError::ReceiveError(
                generic_channel::ReceiveError::Disconnected
            ))
        ));
        let (sender, reply) = generic_channel::channel().unwrap();
        controller.send(ProfilerMsg::Get(key, sender)).unwrap();
        assert!(
            matches!(reply.try_recv_timeout(std::time::Duration::from_secs(2)),
            Ok(ProfilerData::Record(values)) if values == [Duration::ZERO])
        );
        let (sender, reply) = generic_channel::channel().unwrap();
        controller.send(ProfilerMsg::Exit(sender)).unwrap();
        assert!(
            reply
                .try_recv_timeout(std::time::Duration::from_secs(2))
                .is_ok()
        );
        handle.join().unwrap();
    }

    #[test]
    fn invalid_intervals_do_not_spend_the_content_profile_budget() {
        let (_sender, receiver) = generic_channel::channel().unwrap();
        let mut profiler = Profiler::new(receiver, None, None);
        profiler.content_samples = MAX_CONTENT_SAMPLES - 1;
        let now = CrossProcessInstant::now();
        let key = (ProfilerCategory::Layout, None);
        profiler.record_content_sample(ProfilerMsg::Time(
            key.clone(),
            (now, CrossProcessInstant::epoch()),
        ));
        profiler.record_content_sample(ProfilerMsg::Time(key.clone(), (now, now)));
        profiler.record_content_sample(ProfilerMsg::Time(key.clone(), (now, now)));
        assert_eq!(profiler.content_samples, MAX_CONTENT_SAMPLES);
        assert_eq!(profiler.buckets[&key], [Duration::ZERO]);
    }

    #[test]
    fn opaque_inputs_and_multibyte_terminal_labels_are_handled() {
        for label in ["data:text/plain,hello", "file:///tmp/a", ""] {
            assert_eq!(profile_origin(label), "opaque");
        }
        let metadata = Some(TimerMetadata {
            url: format!("{}é", "a".repeat(29)),
            iframe: TimerMetadataFrameType::RootWindow,
            incremental: TimerMetadataReflowType::FirstReflow,
        });
        assert!(metadata.format(&None).contains(&"a".repeat(29)));
        let (control, content) = Profiler::create_with_reporter(&None, None);
        assert!(control.0.is_none() && content.0.is_none());
    }
}
