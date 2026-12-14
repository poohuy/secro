/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

mod common;
#[path = "common/fixture_view.rs"]
mod fixture_view;

use std::cell::{Cell, RefCell};
use std::net::TcpListener;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use cookie::Cookie;
use embedder_traits::WebResourceResponse;
use http::HeaderValue;
use http_body_util::combinators::BoxBody;
use hyper::body::{Bytes, Incoming};
use hyper::{Request as HyperRequest, Response as HyperResponse};
use net::test_util::{Server, make_body, make_server_with_listener};
use net_traits::CookieSource;
use servo::{
    JSValue, Servo, ServoUrl, SiteData, StorageType, WebResourceLoad, WebView, WebViewDelegate,
};

use crate::common::{ServoTest, evaluate_javascript};
use crate::fixture_view::{open_loopback_view, open_view, wait_for_document};

const PAGE: &[u8] = b"<!doctype html><title>Site data fixture</title>";

fn load_fixture(servo: &ServoTest, view: &WebView, url: &url::Url) {
    view.load(url.clone());
    wait_for_document(servo, view, url);
    assert_eq!(
        evaluate_javascript(
            servo,
            view.clone(),
            "document.title === 'Site data fixture' ? document.title : [document.title, document.body?.textContent.trim().slice(0, 400)].join(' - ')"
        ),
        Ok(JSValue::String("Site data fixture".into())),
        "{url}"
    );
}

#[derive(Default)]
struct SiteDataPage {
    expected: RefCell<Option<url::Url>>,
}

impl WebViewDelegate for SiteDataPage {
    fn load_web_resource(&self, _: WebView, load: WebResourceLoad) {
        let url = load.request().url.clone().into_url();
        let mut response = WebResourceResponse::new(url.clone());
        if self.expected.borrow().as_ref() != Some(&url) {
            response.status_code = http::StatusCode::NOT_FOUND;
            load.intercept(response).finish();
            return;
        }
        response.headers.insert(
            http::header::CONTENT_TYPE,
            HeaderValue::from_static("text/html"),
        );
        let mut stream = load.intercept(response);
        stream.send_body_data(PAGE.to_vec());
        stream.finish();
    }
}

pub struct WebViewTest {
    servo_test: ServoTest,
    delegate: Rc<SiteDataPage>,
    webview: WebView,
}

impl WebViewTest {
    fn new() -> Self {
        let servo_test = ServoTest::new();
        let delegate = Rc::new(SiteDataPage::default());
        let webview = open_view(&servo_test, delegate.clone());

        Self {
            servo_test,
            delegate,
            webview,
        }
    }

    fn servo(&self) -> &Servo {
        self.servo_test.servo()
    }

    fn load_and_wait(&self, url: ServoUrl) {
        let url = url.into_url();
        *self.delegate.expected.borrow_mut() = Some(url.clone());
        load_fixture(&self.servo_test, &self.webview, &url);
    }

    fn evaluate_javascript(&self, script: &str) -> JSValue {
        evaluate_javascript(&self.servo_test, self.webview.clone(), script)
            .expect("site data fixture script must succeed")
    }
}

// Note: MSRV currently rejects a borrowed callback here. Can be switched back
// to a borrowed callback once MSRV is eventually bumped, so this can become:
// `type TestSiteDataStep<'a> = (SiteData, Option<&'a dyn Fn(&SiteData)>);`
type TestSiteDataStep<'a> = (SiteData, Option<Box<dyn Fn(&SiteData) + 'a>>);

fn run_test_site_data_steps(webview_test: &WebViewTest, steps: &[TestSiteDataStep]) {
    for (site, callback) in steps {
        let url = ServoUrl::parse(&format!("http://www.{}/", site.name())).unwrap();
        webview_test.load_and_wait(url);

        let storage_types = site.storage_types();

        if storage_types.contains(StorageType::Cookies) {
            webview_test.evaluate_javascript("document.cookie = 'foo=bar';");
        }

        if storage_types.contains(StorageType::Local) {
            webview_test.evaluate_javascript("localStorage.setItem('foo', 'bar');");
        }

        if storage_types.contains(StorageType::Session) {
            webview_test.evaluate_javascript("sessionStorage.setItem('foo', 'bar');");
        }

        if let Some(callback) = callback {
            callback(site);
        }
    }
}

#[test]
fn list_and_clear_report_each_failed_store_and_profile() {
    use servo::{Opts, SiteDataError, SiteDataFailure, SiteDataProfile};

    let directory = tempfile::tempdir().unwrap();
    let cookies = directory.path().join("cookie_jar.json");
    let workers = directory.path().join("service-workers-v1.sqlite");
    std::fs::write(&cookies, b"unreadable fixture").unwrap();
    std::fs::create_dir(&workers).unwrap();
    let fixture = ServoTest::new_with_builder(|builder| {
        builder.opts(Opts {
            storage_directory: Some(directory.path().to_owned()),
            ..crate::common::test_opts()
        })
    });
    let manager = fixture.servo.site_data_manager();
    let types = StorageType::Cookies | StorageType::Session | StorageType::ServiceWorkers;
    let expected = [
        SiteDataFailure {
            storage_type: StorageType::ServiceWorkers,
            profile: SiteDataProfile::Both,
            error: SiteDataError::Storage,
        },
        SiteDataFailure {
            storage_type: StorageType::Cookies,
            profile: SiteDataProfile::Public,
            error: SiteDataError::Storage,
        },
    ];
    assert_eq!(manager.site_data_with_status(types).failures, expected);
    assert_eq!(
        manager
            .clear_site_data(&["example.test"], types)
            .unwrap_err(),
        expected
    );
    assert_eq!(std::fs::read(&cookies).unwrap(), b"unreadable fixture");
    std::fs::remove_dir(workers).unwrap();
    manager.try_clear_cookies().unwrap();
    assert!(manager.site_data_with_status(types).failures.is_empty());
    manager.clear_site_data(&["example.test"], types).unwrap();
}

#[test]
fn test_site_data() {
    let webview_test = WebViewTest::new();

    let site_data_manager = webview_test.servo().site_data_manager();

    let sites = site_data_manager.site_data(StorageType::Cookies);
    assert_eq!(sites.len(), 0);
    let sites = site_data_manager.site_data(StorageType::Local);
    assert_eq!(sites.len(), 0);
    let sites = site_data_manager.site_data(StorageType::Session);
    assert_eq!(sites.len(), 0);
    let sites = site_data_manager.site_data(StorageType::all());
    assert_eq!(sites.len(), 0);

    let steps: &[TestSiteDataStep] = &[
        (
            SiteData::new("site-data-0.test", StorageType::Cookies),
            Some(Box::new(|_| {
                let sites = site_data_manager.site_data(StorageType::Cookies);
                assert_eq!(
                    &sites,
                    &[SiteData::new("site-data-0.test", StorageType::Cookies),]
                );
                let sites = site_data_manager.site_data(StorageType::Local);
                assert_eq!(sites.len(), 0);
                let sites = site_data_manager.site_data(StorageType::Session);
                assert_eq!(sites.len(), 0);
                let sites = site_data_manager.site_data(StorageType::all());
                assert_eq!(
                    &sites,
                    &[SiteData::new("site-data-0.test", StorageType::Cookies),]
                );
            })),
        ),
        (
            SiteData::new("site-data-1.test", StorageType::Local),
            Some(Box::new(|_| {
                let sites = site_data_manager.site_data(StorageType::Cookies);
                assert_eq!(
                    &sites,
                    &[SiteData::new("site-data-0.test", StorageType::Cookies),]
                );
                let sites = site_data_manager.site_data(StorageType::Local);
                assert_eq!(
                    &sites,
                    &[SiteData::new("site-data-1.test", StorageType::Local),]
                );
                let sites = site_data_manager.site_data(StorageType::Session);
                assert_eq!(sites.len(), 0);
                let sites = site_data_manager.site_data(StorageType::all());
                assert_eq!(
                    &sites,
                    &[
                        SiteData::new("site-data-0.test", StorageType::Cookies),
                        SiteData::new("site-data-1.test", StorageType::Local),
                    ]
                );
            })),
        ),
        (
            SiteData::new("site-data-2.test", StorageType::Session),
            Some(Box::new(|_| {
                let sites = site_data_manager.site_data(StorageType::Cookies);
                assert_eq!(
                    &sites,
                    &[SiteData::new("site-data-0.test", StorageType::Cookies),]
                );
                let sites = site_data_manager.site_data(StorageType::Local);
                assert_eq!(
                    &sites,
                    &[SiteData::new("site-data-1.test", StorageType::Local),]
                );
                let sites = site_data_manager.site_data(StorageType::Session);
                assert_eq!(
                    &sites,
                    &[SiteData::new("site-data-2.test", StorageType::Session),]
                );
                let sites = site_data_manager.site_data(StorageType::all());
                assert_eq!(
                    &sites,
                    &[
                        SiteData::new("site-data-0.test", StorageType::Cookies),
                        SiteData::new("site-data-1.test", StorageType::Local),
                        SiteData::new("site-data-2.test", StorageType::Session),
                    ]
                );
            })),
        ),
        (
            SiteData::new(
                "site-data-3.test",
                StorageType::Cookies | StorageType::Local | StorageType::Session,
            ),
            Some(Box::new(|_| {
                let sites = site_data_manager.site_data(StorageType::Cookies);
                assert_eq!(
                    &sites,
                    &[
                        SiteData::new("site-data-0.test", StorageType::Cookies),
                        SiteData::new("site-data-3.test", StorageType::Cookies),
                    ]
                );
                let sites = site_data_manager.site_data(StorageType::Local);
                assert_eq!(
                    &sites,
                    &[
                        SiteData::new("site-data-1.test", StorageType::Local),
                        SiteData::new("site-data-3.test", StorageType::Local),
                    ]
                );
                let sites = site_data_manager.site_data(StorageType::Session);
                assert_eq!(
                    &sites,
                    &[
                        SiteData::new("site-data-2.test", StorageType::Session),
                        SiteData::new("site-data-3.test", StorageType::Session),
                    ]
                );
                let sites = site_data_manager.site_data(StorageType::all());
                assert_eq!(
                    &sites,
                    &[
                        SiteData::new("site-data-0.test", StorageType::Cookies),
                        SiteData::new("site-data-1.test", StorageType::Local),
                        SiteData::new("site-data-2.test", StorageType::Session),
                        SiteData::new(
                            "site-data-3.test",
                            StorageType::Cookies | StorageType::Local | StorageType::Session
                        ),
                    ]
                );
            })),
        ),
    ];

    run_test_site_data_steps(&webview_test, steps);
}

#[test]
fn test_clear_site_data_cookies() {
    let webview_test = WebViewTest::new();

    let site_data_manager = webview_test.servo().site_data_manager();

    let sites = site_data_manager.site_data(StorageType::all());
    assert_eq!(sites.len(), 0);

    let steps: &[TestSiteDataStep] = &[
        (
            SiteData::new("site-data-0a.test", StorageType::Cookies),
            None,
        ),
        (
            SiteData::new("site-data-0b.test", StorageType::Cookies),
            None,
        ),
        (
            SiteData::new("site-data-0c.test", StorageType::Cookies),
            None,
        ),
        (SiteData::new("site-data-1.test", StorageType::Local), None),
        (
            SiteData::new("site-data-2.test", StorageType::Session),
            None,
        ),
        (
            SiteData::new(
                "site-data-3.test",
                StorageType::Cookies | StorageType::Local | StorageType::Session,
            ),
            None,
        ),
    ];

    run_test_site_data_steps(&webview_test, steps);

    let sites = site_data_manager.site_data(StorageType::all());
    assert_eq!(
        &sites,
        &[
            SiteData::new("site-data-0a.test", StorageType::Cookies),
            SiteData::new("site-data-0b.test", StorageType::Cookies),
            SiteData::new("site-data-0c.test", StorageType::Cookies),
            SiteData::new("site-data-1.test", StorageType::Local),
            SiteData::new("site-data-2.test", StorageType::Session),
            SiteData::new(
                "site-data-3.test",
                StorageType::Cookies | StorageType::Local | StorageType::Session
            ),
        ]
    );

    site_data_manager
        .clear_site_data(&["site-data-0.test"], StorageType::Cookies)
        .unwrap();

    let sites = site_data_manager.site_data(StorageType::all());
    assert_eq!(
        &sites,
        &[
            SiteData::new("site-data-0a.test", StorageType::Cookies),
            SiteData::new("site-data-0b.test", StorageType::Cookies),
            SiteData::new("site-data-0c.test", StorageType::Cookies),
            SiteData::new("site-data-1.test", StorageType::Local),
            SiteData::new("site-data-2.test", StorageType::Session),
            SiteData::new(
                "site-data-3.test",
                StorageType::Cookies | StorageType::Local | StorageType::Session
            ),
        ]
    );

    site_data_manager
        .clear_site_data(&["site-data-0a.test"], StorageType::Cookies)
        .unwrap();

    let sites = site_data_manager.site_data(StorageType::all());
    assert_eq!(
        &sites,
        &[
            SiteData::new("site-data-0b.test", StorageType::Cookies),
            SiteData::new("site-data-0c.test", StorageType::Cookies),
            SiteData::new("site-data-1.test", StorageType::Local),
            SiteData::new("site-data-2.test", StorageType::Session),
            SiteData::new(
                "site-data-3.test",
                StorageType::Cookies | StorageType::Local | StorageType::Session
            ),
        ]
    );

    site_data_manager
        .clear_site_data(
            &["site-data-0c.test", "site-data-3.test"],
            StorageType::Cookies,
        )
        .unwrap();

    let sites = site_data_manager.site_data(StorageType::all());
    assert_eq!(
        &sites,
        &[
            SiteData::new("site-data-0b.test", StorageType::Cookies),
            SiteData::new("site-data-1.test", StorageType::Local),
            SiteData::new("site-data-2.test", StorageType::Session),
            SiteData::new(
                "site-data-3.test",
                StorageType::Local | StorageType::Session
            ),
        ]
    );
}

#[test]
fn test_clear_site_data_local() {
    let webview_test = WebViewTest::new();

    let site_data_manager = webview_test.servo().site_data_manager();

    let sites = site_data_manager.site_data(StorageType::all());
    assert_eq!(sites.len(), 0);

    let steps: &[TestSiteDataStep] = &[
        (
            SiteData::new("site-data-0.test", StorageType::Cookies),
            None,
        ),
        (SiteData::new("site-data-1a.test", StorageType::Local), None),
        (SiteData::new("site-data-1b.test", StorageType::Local), None),
        (SiteData::new("site-data-1c.test", StorageType::Local), None),
        (
            SiteData::new("site-data-2.test", StorageType::Session),
            None,
        ),
        (
            SiteData::new(
                "site-data-3.test",
                StorageType::Cookies | StorageType::Local | StorageType::Session,
            ),
            None,
        ),
    ];

    run_test_site_data_steps(&webview_test, steps);

    let sites = site_data_manager.site_data(StorageType::all());
    assert_eq!(
        &sites,
        &[
            SiteData::new("site-data-0.test", StorageType::Cookies),
            SiteData::new("site-data-1a.test", StorageType::Local),
            SiteData::new("site-data-1b.test", StorageType::Local),
            SiteData::new("site-data-1c.test", StorageType::Local),
            SiteData::new("site-data-2.test", StorageType::Session),
            SiteData::new(
                "site-data-3.test",
                StorageType::Cookies | StorageType::Local | StorageType::Session
            ),
        ]
    );

    site_data_manager
        .clear_site_data(&["site-data-1.test"], StorageType::Local)
        .unwrap();

    let sites = site_data_manager.site_data(StorageType::all());
    assert_eq!(
        &sites,
        &[
            SiteData::new("site-data-0.test", StorageType::Cookies),
            SiteData::new("site-data-1a.test", StorageType::Local),
            SiteData::new("site-data-1b.test", StorageType::Local),
            SiteData::new("site-data-1c.test", StorageType::Local),
            SiteData::new("site-data-2.test", StorageType::Session),
            SiteData::new(
                "site-data-3.test",
                StorageType::Cookies | StorageType::Local | StorageType::Session
            ),
        ]
    );

    site_data_manager
        .clear_site_data(&["site-data-1a.test"], StorageType::Local)
        .unwrap();

    let sites = site_data_manager.site_data(StorageType::all());
    assert_eq!(
        &sites,
        &[
            SiteData::new("site-data-0.test", StorageType::Cookies),
            SiteData::new("site-data-1b.test", StorageType::Local),
            SiteData::new("site-data-1c.test", StorageType::Local),
            SiteData::new("site-data-2.test", StorageType::Session),
            SiteData::new(
                "site-data-3.test",
                StorageType::Cookies | StorageType::Local | StorageType::Session
            ),
        ]
    );

    site_data_manager
        .clear_site_data(
            &["site-data-1c.test", "site-data-3.test"],
            StorageType::Local,
        )
        .unwrap();

    let sites = site_data_manager.site_data(StorageType::all());
    assert_eq!(
        &sites,
        &[
            SiteData::new("site-data-0.test", StorageType::Cookies),
            SiteData::new("site-data-1b.test", StorageType::Local),
            SiteData::new("site-data-2.test", StorageType::Session),
            SiteData::new(
                "site-data-3.test",
                StorageType::Cookies | StorageType::Session
            ),
        ]
    );
}

#[test]
fn test_clear_site_data_session() {
    let webview_test = WebViewTest::new();

    let site_data_manager = webview_test.servo().site_data_manager();

    let sites = site_data_manager.site_data(StorageType::all());
    assert_eq!(sites.len(), 0);

    let steps: &[TestSiteDataStep] = &[
        (
            SiteData::new("site-data-0.test", StorageType::Cookies),
            None,
        ),
        (SiteData::new("site-data-1.test", StorageType::Local), None),
        (
            SiteData::new("site-data-2a.test", StorageType::Session),
            None,
        ),
        (
            SiteData::new("site-data-2b.test", StorageType::Session),
            None,
        ),
        (
            SiteData::new("site-data-2c.test", StorageType::Session),
            None,
        ),
        (
            SiteData::new(
                "site-data-3.test",
                StorageType::Cookies | StorageType::Local | StorageType::Session,
            ),
            None,
        ),
    ];

    run_test_site_data_steps(&webview_test, steps);

    let sites = site_data_manager.site_data(StorageType::all());
    assert_eq!(
        &sites,
        &[
            SiteData::new("site-data-0.test", StorageType::Cookies),
            SiteData::new("site-data-1.test", StorageType::Local),
            SiteData::new("site-data-2a.test", StorageType::Session),
            SiteData::new("site-data-2b.test", StorageType::Session),
            SiteData::new("site-data-2c.test", StorageType::Session),
            SiteData::new(
                "site-data-3.test",
                StorageType::Cookies | StorageType::Local | StorageType::Session
            ),
        ]
    );

    site_data_manager
        .clear_site_data(&["site-data-2.test"], StorageType::Session)
        .unwrap();

    let sites = site_data_manager.site_data(StorageType::all());
    assert_eq!(
        &sites,
        &[
            SiteData::new("site-data-0.test", StorageType::Cookies),
            SiteData::new("site-data-1.test", StorageType::Local),
            SiteData::new("site-data-2a.test", StorageType::Session),
            SiteData::new("site-data-2b.test", StorageType::Session),
            SiteData::new("site-data-2c.test", StorageType::Session),
            SiteData::new(
                "site-data-3.test",
                StorageType::Cookies | StorageType::Local | StorageType::Session
            ),
        ]
    );

    site_data_manager
        .clear_site_data(&["site-data-2a.test"], StorageType::Session)
        .unwrap();

    let sites = site_data_manager.site_data(StorageType::all());
    assert_eq!(
        &sites,
        &[
            SiteData::new("site-data-0.test", StorageType::Cookies),
            SiteData::new("site-data-1.test", StorageType::Local),
            SiteData::new("site-data-2b.test", StorageType::Session),
            SiteData::new("site-data-2c.test", StorageType::Session),
            SiteData::new(
                "site-data-3.test",
                StorageType::Cookies | StorageType::Local | StorageType::Session
            ),
        ]
    );

    site_data_manager
        .clear_site_data(
            &["site-data-2c.test", "site-data-3.test"],
            StorageType::Session,
        )
        .unwrap();

    let sites = site_data_manager.site_data(StorageType::all());
    assert_eq!(
        &sites,
        &[
            SiteData::new("site-data-0.test", StorageType::Cookies),
            SiteData::new("site-data-1.test", StorageType::Local),
            SiteData::new("site-data-2b.test", StorageType::Session),
            SiteData::new(
                "site-data-3.test",
                StorageType::Cookies | StorageType::Local
            ),
        ]
    );
}

#[test]
fn test_clear_cookies() {
    let fixture = WebViewTest::new();
    fixture.load_and_wait(ServoUrl::parse("http://www.site-data-0.test/").unwrap());
    let cookies = fixture.evaluate_javascript(
        "document.cookie = 'foo1=bar1'; document.cookie = 'foo2=bar2'; document.cookie = 'foo3=bar3'; document.cookie",
    );
    assert_eq!(
        cookies,
        JSValue::String("foo1=bar1; foo2=bar2; foo3=bar3".into())
    );
    fixture.servo().site_data_manager().clear_cookies(None);
    assert_eq!(
        fixture.evaluate_javascript("document.cookie"),
        JSValue::String(String::new())
    );
}

fn cookie_server(
    handle: impl Fn(&HyperRequest<Incoming>, &mut http::HeaderMap) + Send + Sync + 'static,
) -> (Server, url::Url) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = url::Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
    let (server, _) = make_server_with_listener(
        listener,
        move |request, response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            let headers = response.headers_mut();
            headers.insert(
                http::header::CONTENT_TYPE,
                HeaderValue::from_static("text/html"),
            );
            handle(&request, headers);
            *response.body_mut() = make_body(PAGE.to_vec());
        },
    );
    (server, url)
}

fn load_page_with_cookie(servo: &ServoTest) -> (WebView, url::Url) {
    let (server, url) = cookie_server(|_, headers| {
        headers.insert(
            http::header::SET_COOKIE,
            HeaderValue::from_static("foo=bar; Path=/"),
        );
    });
    let view = open_loopback_view(servo, &url);
    load_fixture(servo, &view, &url);
    server.close();
    (view, url)
}

#[test]
fn test_get_cookie() {
    let servo_test = ServoTest::new();

    let (_view, url) = load_page_with_cookie(&servo_test);

    let cookies = servo_test
        .servo()
        .site_data_manager()
        .cookies_for_url(url, CookieSource::NonHTTP);
    assert_eq!(cookies.len(), 1);
    assert_eq!(cookies[0].name(), "foo");
    assert_eq!(cookies[0].value(), "bar");
}

#[test]
fn test_set_cookie() {
    let servo_test = ServoTest::new();

    let received_cookie: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let received_cookie_clone = received_cookie.clone();

    let (server, page_url) = cookie_server(move |request, _| {
        if request.uri().path() == "/check-cookie" {
            *received_cookie_clone.lock().unwrap() = request
                .headers()
                .get(http::header::COOKIE)
                .map(|value| value.to_str().unwrap().to_owned());
        }
    });
    let webview = open_loopback_view(&servo_test, &page_url);
    load_fixture(&servo_test, &webview, &page_url);

    // Set a cookie via the site data manager.
    let cookie = Cookie::build(("foo", "bar")).path("/").build();
    servo_test
        .servo()
        .site_data_manager()
        .set_cookie_for_url(page_url.clone(), cookie, None);

    // Verify it is returned by get_cookies_for_url.
    // Don't need sync call because set and get messages are processed in order.
    let cookies = servo_test
        .servo()
        .site_data_manager()
        .cookies_for_url(page_url.clone(), CookieSource::HTTP);
    assert_eq!(cookies.len(), 1);
    assert_eq!(cookies[0].name(), "foo");
    assert_eq!(cookies[0].value(), "bar");

    // Load the page again and verify the cookie is sent in the request.
    load_fixture(
        &servo_test,
        &webview,
        &page_url.join("check-cookie").unwrap(),
    );
    server.close();

    assert_eq!(
        *received_cookie.lock().unwrap(),
        Some("foo=bar".to_string())
    );
}

#[test]
fn test_get_cookie_async() {
    let servo_test = ServoTest::new();

    let (_view, url) = load_page_with_cookie(&servo_test);

    // Issue an async cookie request and verify it does not block.
    let result: Rc<RefCell<Option<Vec<Cookie<'static>>>>> = Rc::new(RefCell::new(None));
    let continued_after_call = Rc::new(Cell::new(false));
    let continued_clone = continued_after_call.clone();
    let result_clone = result.clone();
    servo_test
        .servo()
        .site_data_manager()
        .cookies_for_url_async(url, CookieSource::NonHTTP, move |cookies| {
            assert!(continued_clone.get(), "callback fired synchronously");
            *result_clone.borrow_mut() = Some(cookies);
        });
    assert!(result.borrow().is_none(), "result available before spin");
    continued_after_call.set(true);

    // Spin the event loop until the callback fires.
    let result_clone = result.clone();
    servo_test.spin(move || result_clone.borrow().is_none());

    let cookies = result.borrow();
    let cookies = cookies.as_ref().unwrap();
    assert_eq!(cookies.len(), 1);
    assert_eq!(cookies[0].name(), "foo");
    assert_eq!(cookies[0].value(), "bar");
}
