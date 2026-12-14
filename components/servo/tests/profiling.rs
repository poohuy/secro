/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

mod common;

use std::rc::Rc;
use std::time::{Duration, Instant};

use embedder_traits::WebResourceResponse;
use http::{HeaderValue, header};
use servo::{JSValue, LoadStatus, Opts, WebResourceLoad, WebView, WebViewBuilder, WebViewDelegate};

use crate::common::{ServoTest, evaluate_javascript};

struct TestPage;

impl WebViewDelegate for TestPage {
    fn load_web_resource(&self, _: WebView, load: WebResourceLoad) {
        let mut response = WebResourceResponse::new(load.request().url.clone().into_url());
        response
            .headers
            .insert(header::CONTENT_TYPE, HeaderValue::from_static("text/html"));
        let mut stream = load.intercept(response);
        stream.send_body_data(b"<!doctype html><title>trace fixture</title><p>sample</p>".to_vec());
        stream.finish();
    }
}

#[test]
fn timing_trace_records_public_origins_and_omits_private_navigation() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("trace.html");
    {
        let servo = ServoTest::new_with_builder(|builder| {
            builder.opts(Opts {
                storage_directory: Some(directory.path().to_owned()),
                time_profiler_trace_path: Some(path.to_str().unwrap().to_owned()),
                ..crate::common::test_opts()
            })
        });
        let delegate = Rc::new(TestPage);
        for (is_private, url) in [
            (true, "https://private-trace.test/private-detail"),
            (
                false,
                "https://public-trace.test/path-detail?query-detail#fragment-detail",
            ),
        ] {
            let view = WebViewBuilder::new(servo.servo(), servo.rendering_context.clone())
                .private(is_private)
                .url(url.parse().unwrap())
                .delegate(delegate.clone())
                .build();
            let deadline = Instant::now() + Duration::from_secs(30);
            servo.spin(|| {
                assert!(
                    Instant::now() < deadline,
                    "Trace fixture navigation timed out"
                );
                view.load_status() != LoadStatus::Complete ||
                    view.page_title().as_deref() != Some("trace fixture")
            });
            assert_eq!(
                evaluate_javascript(
                    &servo,
                    view,
                    "document.querySelector('p').getBoundingClientRect().height > 0"
                ),
                Ok(JSValue::Boolean(true))
            );
        }
    }
    let trace = std::fs::read_to_string(path).unwrap();
    let (_, events) = trace.split_once("window.TRACES = [").unwrap();
    let (events, _) = events.split_once("];").expect("complete trace");
    let entries: Vec<serde_json::Value> =
        serde_json::from_str(&format!("[{}]", events.trim().trim_end_matches(','))).unwrap();
    assert!(
        entries
            .iter()
            .any(|entry| entry["metadata"]["url"] == "https://public-trace.test")
    );
    for detail in [
        "private-trace.test",
        "private-detail",
        "path-detail",
        "query-detail",
        "fragment-detail",
    ] {
        assert!(!events.contains(detail), "Timing trace retained {detail}");
    }
}
