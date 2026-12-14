/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::collections::HashMap;
use std::env;
use std::fs::File;
use std::io::{BufReader, Read};
use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::sync::OnceLock;

use http::Uri;
use http::uri::Authority;
use parking_lot::Mutex;
use servo_config::opts;

static HOST_TABLE: OnceLock<Mutex<Option<HashMap<String, IpAddr>>>> = OnceLock::new();

fn create_host_table() -> Option<HashMap<String, IpAddr>> {
    let path = env::var_os("HOST_FILE")
        .map(PathBuf::from)
        .or_else(|| opts::try_get().and_then(|opts| opts.host_file.clone()))?;

    let file = File::open(path).ok()?;
    let mut reader = BufReader::new(file);

    let mut lines = String::new();
    reader.read_to_string(&mut lines).ok()?;

    Some(parse_hostsfile(&lines))
}

fn normalize_host_table(table: HashMap<String, IpAddr>) -> HashMap<String, IpAddr> {
    table
        .into_iter()
        .map(|(host, ip)| (host.to_ascii_lowercase(), ip))
        .collect()
}

#[cfg_attr(not(feature = "test-util"), expect(dead_code))]
pub fn replace_host_table(table: HashMap<String, IpAddr>) {
    *HOST_TABLE.get_or_init(|| Mutex::new(None)).lock() = Some(normalize_host_table(table));
}

pub fn parse_hostsfile(hostsfile_content: &str) -> HashMap<String, IpAddr> {
    hostsfile_content
        .lines()
        .filter_map(|line| {
            let mut iter = line.split('#').next().unwrap().split_whitespace();
            Some((iter.next()?.parse().ok()?, iter))
        })
        .flat_map(|(ip, hosts)| {
            hosts
                .filter(|host| {
                    let invalid = [
                        '\0', '\t', '\n', '\r', ' ', '#', '%', '/', ':', '?', '@', '[', '\\', ']',
                    ];
                    host.parse::<Ipv4Addr>().is_err() && !host.contains(&invalid[..])
                })
                .map(move |host| (host.to_ascii_lowercase(), ip))
        })
        .collect()
}

fn lookup_host_replacement(table: &HashMap<String, IpAddr>, host: &str) -> Option<IpAddr> {
    table.get(host).copied().or_else(|| {
        // Hosts entries are matched literally; only a trailing dot is ignored.
        // Wildcard CSP host-part patterns are not implemented here.
        host.strip_suffix('.')
            .filter(|host_without_trailing_dot| !host_without_trailing_dot.is_empty())
            .and_then(|host_without_trailing_dot| table.get(host_without_trailing_dot).copied())
    })
}

/// Whether the hosts-file override may still need a blocking initialization.
///
/// Returns `false` once the host table has been initialized, so callers can
/// avoid scheduling blocking work after the first lookup.
pub(crate) fn host_override_configured() -> bool {
    HOST_TABLE.get().is_none() &&
        (env::var_os("HOST_FILE").is_some() ||
            opts::try_get().is_some_and(|opts| opts.host_file.is_some()))
}

pub(crate) fn connection_destination(uri: Uri) -> Result<Uri, http::Error> {
    let table = HOST_TABLE.get_or_init(|| Mutex::new(create_host_table()));
    let replacement = uri.host().and_then(|host| {
        table
            .lock()
            .as_ref()
            .and_then(|table| lookup_host_replacement(table, &host.to_ascii_lowercase()))
    });
    apply_host_replacement(uri, replacement)
}

fn apply_host_replacement(uri: Uri, replacement: Option<IpAddr>) -> Result<Uri, http::Error> {
    let Some(original) = uri.authority() else {
        return Ok(uri);
    };
    if replacement.is_none() && !original.as_str().contains('@') {
        return Ok(uri);
    }
    let host = match replacement {
        Some(IpAddr::V6(ip)) => format!("[{ip}]"),
        Some(IpAddr::V4(ip)) => ip.to_string(),
        None => original.host().to_owned(),
    };
    let authority = match original.port() {
        Some(port) => format!("{host}:{}", port.as_str()),
        None => host,
    };
    let mut parts = uri.into_parts();
    parts.authority = Some(Authority::from_maybe_shared(authority)?);
    Ok(Uri::from_parts(parts)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_override_preserves_address_family_port_and_request_path() {
        let table = parse_hostsfile("::1 V6.Example\n127.0.0.1 v4.example");

        for (source, expected) in [
            ("http://v6.example:9080/x?q=1", "http://[::1]:9080/x?q=1"),
            ("https://v6.example./", "https://[::1]/"),
            ("http://v4.example:8080/", "http://127.0.0.1:8080/"),
            ("http://other.example:8080/", "http://other.example:8080/"),
            ("http://[::1]:8080/", "http://[::1]:8080/"),
            ("http://user@v6.example/", "http://[::1]/"),
            ("https://user@other.example/", "https://other.example/"),
        ] {
            let uri: Uri = source.parse().unwrap();
            let replacement = lookup_host_replacement(&table, uri.host().unwrap());
            assert_eq!(
                apply_host_replacement(uri, replacement)
                    .unwrap()
                    .to_string(),
                expected
            );
        }
    }

    #[test]
    fn normalize_host_table_lowercases_host_names() {
        let ip: IpAddr = "::1".parse().unwrap();
        let table = normalize_host_table(HashMap::from([("V6.Example".to_owned(), ip)]));
        assert_eq!(table.get("v6.example"), Some(&ip));
    }
}
