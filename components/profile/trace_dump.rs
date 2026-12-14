/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! A module for writing time profiler traces out to a self contained HTML file.

use std::io::{self, Write};
use std::{fs, path};

use profile_traits::time::{ProfilerCategory, TimerMetadata};
use serde::Serialize;
use servo_base::cross_process_instant::CrossProcessInstant;

/// An RAII class for writing the HTML trace dump.
#[derive(Debug)]
pub struct TraceDump {
    file: fs::File,
}

#[derive(Debug, Serialize)]
struct TraceEntry {
    category: ProfilerCategory,
    metadata: Option<TimerMetadata>,

    #[serde(rename = "startTime")]
    start_time: u64,

    #[serde(rename = "endTime")]
    end_time: u64,
}

impl TraceDump {
    /// Create a new TraceDump and write the prologue of the HTML file out to
    /// disk.
    pub fn new<P>(trace_file_path: P) -> io::Result<TraceDump>
    where
        P: AsRef<path::Path>,
    {
        let mut file = fs::File::create(trace_file_path)?;
        write_prologue(&mut file)?;
        Ok(TraceDump { file })
    }

    /// Write one trace to the trace dump file.
    pub fn write_one(
        &mut self,
        category: &(ProfilerCategory, Option<TimerMetadata>),
        start_time: CrossProcessInstant,
        end_time: CrossProcessInstant,
    ) -> io::Result<()> {
        let entry = TraceEntry {
            category: category.0,
            metadata: category.1.clone(),
            start_time: (start_time - CrossProcessInstant::epoch()).whole_nanoseconds() as u64,
            end_time: (end_time - CrossProcessInstant::epoch()).whole_nanoseconds() as u64,
        };
        write_entry(&mut self.file, &entry)
    }
}

fn write_entry(mut output: impl Write, entry: &TraceEntry) -> io::Result<()> {
    // The HTML parser sees this text before it is interpreted as JavaScript.
    let json = serde_json::to_string(entry)?;
    writeln!(output, "{},", json.replace('<', r"\u003c"))
}

impl Drop for TraceDump {
    /// Write the epilogue of the trace dump HTML file out to disk on
    /// destruction.
    fn drop(&mut self) {
        if let Err(error) = write_epilogue(&mut self.file) {
            log::warn!("Could not finish the profiling trace: {:?}", error.kind());
        }
    }
}

fn write_prologue(file: &mut fs::File) -> io::Result<()> {
    writeln!(file, "{}", include_str!("./trace-dump-prologue-1.html"))?;
    writeln!(file, "{}", include_str!("./trace-dump.css"))?;
    writeln!(file, "{}", include_str!("./trace-dump-prologue-2.html"))
}

fn write_epilogue(file: &mut fs::File) -> io::Result<()> {
    writeln!(file, "{}", include_str!("./trace-dump-epilogue-1.html"))?;
    writeln!(file, "{}", include_str!("./trace-dump.js"))?;
    writeln!(file, "{}", include_str!("./trace-dump-epilogue-2.html"))
}

#[cfg(test)]
mod tests {
    use profile_traits::time::{TimerMetadataFrameType, TimerMetadataReflowType};

    use super::*;

    #[test]
    fn embedded_trace_round_trips_labels_as_data_and_returns_write_errors() {
        let label = "frame <layout> & graphics 🖼";
        let entry = TraceEntry {
            category: ProfilerCategory::Painting,
            metadata: Some(TimerMetadata {
                url: label.to_owned(),
                iframe: TimerMetadataFrameType::RootWindow,
                incremental: TimerMetadataReflowType::FirstReflow,
            }),
            start_time: 1,
            end_time: 2,
        };
        let mut output = Vec::new();
        write_entry(&mut output, &entry).unwrap();
        let json = std::str::from_utf8(&output)
            .unwrap()
            .strip_suffix(",\n")
            .unwrap();
        assert!(!json.contains('<'));
        let parsed: serde_json::Value = serde_json::from_str(json).unwrap();
        assert_eq!(parsed["metadata"]["url"], label);
        assert_eq!(
            write_entry(&mut [][..], &entry).unwrap_err().kind(),
            io::ErrorKind::WriteZero
        );
    }
}
