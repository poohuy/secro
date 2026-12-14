/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::iter::Filter;
use std::str::Split;

use base64::Engine;
use net_traits::response::{Response, ResponseBody, ResponseType};
use sha2::{Digest, Sha256, Sha384, Sha512};

type StaticCharVec = &'static [char];
/// A "space character" according to:
///
/// <https://html.spec.whatwg.org/multipage/#space-character>
static HTML_SPACE_CHARACTERS: StaticCharVec =
    &['\u{0020}', '\u{0009}', '\u{000a}', '\u{000c}', '\u{000d}'];

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
/// The algorithm used. The order is specified <https://w3c.github.io/webappsec-subresource-integrity>
pub enum Algorithm {
    Sha256 = 1,
    Sha384 = 2,
    Sha512 = 3,
}

impl TryFrom<&str> for Algorithm {
    /// Any error means that it is unsuported.
    type Error = ();

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        match value {
            "sha256" => Ok(Algorithm::Sha256),
            "sha384" => Ok(Algorithm::Sha384),
            "sha512" => Ok(Algorithm::Sha512),
            _ => Err(()),
        }
    }
}

#[derive(Clone, Debug)]
pub struct SriEntry<'a> {
    pub algorithm: Algorithm,
    pub val: &'a str,
    // TODO : Current version of spec does not define any option.
    // Can be refactored into appropriate datastructure when future
    // spec has more details.
    pub opt: Option<&'a str>,
}

impl<'a> SriEntry<'a> {
    pub fn new(algorithm: Algorithm, val: &'a str, opt: Option<&'a str>) -> SriEntry<'a> {
        SriEntry {
            algorithm,
            val,
            opt,
        }
    }
}

fn parse_token<'a>(token: &'a str) -> Option<SriEntry<'a>> {
    // Step 2.1. Let expression-and-options be the result of splitting item on U+003F (?).
    let mut expression_and_option = token.split('?');

    // Step 2.2. Let algorithm-expression be expression-and-options[0].
    let algorithm_expression = expression_and_option.next()?;

    // Step 2.4. Let algorithm-and-value be the result of splitting algorithm-expression on U+002D (-).
    let mut algorithm_and_value = algorithm_expression.split('-');

    // Step 2.5. Let algorithm be algorithm-and-value[0].
    let algorithm = algorithm_and_value.next()?;

    // Step 2.6. If algorithm is not a valid SRI hash algorithm token, then continue.
    let algorithm = algorithm.try_into().ok()?;

    // Step 2.3. Let base64-value be the empty string.
    // Step 2.7. If algorithm-and-value[1] exists, set base64-value to algorithm-and-value[1].
    // A recognized algorithm with a missing or malformed digest still requires a match.
    let digest = algorithm_and_value.next().unwrap_or_default();

    let opt = expression_and_option.next();
    Some(SriEntry::new(algorithm, digest, opt))
}

/// <https://w3c.github.io/webappsec-subresource-integrity/#parse-metadata>
pub fn parsed_metadata<'a>(integrity_metadata: &'a str) -> Vec<SriEntry<'a>> {
    // https://w3c.github.io/webappsec-csp/#grammardef-base64-value

    // Step 1. Let result be the empty set.
    let mut result = vec![];

    // Step 2. For each item returned by splitting metadata on spaces:
    let tokens = split_html_space_chars(integrity_metadata);
    for token in tokens {
        // Step 2.8. Let metadata be the ordered map «["alg" → algorithm, "val" → base64-value]».
        // Step 2.9. Append metadata to result.
        let Some(sri) = parse_token(token) else {
            continue;
        };
        result.push(sri);
    }

    result
}

/// <https://w3c.github.io/webappsec-subresource-integrity/#get-the-strongest-metadata>
pub fn get_strongest_metadata<'a>(integrity_metadata_list: Vec<SriEntry<'a>>) -> Vec<SriEntry<'a>> {
    let Some(strongest) = integrity_metadata_list
        .iter()
        .map(|entry| entry.algorithm)
        .max()
    else {
        return vec![];
    };
    integrity_metadata_list
        .into_iter()
        .filter(|entry| entry.algorithm == strongest)
        .collect()
}

/// <https://w3c.github.io/webappsec-subresource-integrity/#is-response-eligible>
fn is_eligible_for_integrity_validation(response: &Response) -> bool {
    matches!(
        response.response_type,
        ResponseType::Basic | ResponseType::Default | ResponseType::Cors
    )
}

/// <https://w3c.github.io/webappsec-subresource-integrity/#does-response-match-metadatalist>
pub fn is_response_integrity_valid(integrity_metadata: &str, response: &Response) -> bool {
    let strongest = get_strongest_metadata(parsed_metadata(integrity_metadata));
    let Some(first) = strongest.first() else {
        return true;
    };
    if !is_eligible_for_integrity_validation(response) {
        return false;
    }
    let body = response.body.lock();
    let bytes: &[u8] = match &*body {
        ResponseBody::Done(bytes) => bytes,
        ResponseBody::Empty => &[],
        ResponseBody::Receiving(_) => return false,
    };
    let base64 = base64::engine::general_purpose::STANDARD;
    let digest = match first.algorithm {
        Algorithm::Sha256 => base64.encode(Sha256::digest(bytes)),
        Algorithm::Sha384 => base64.encode(Sha384::digest(bytes)),
        Algorithm::Sha512 => base64.encode(Sha512::digest(bytes)),
    };
    strongest.iter().any(|entry| entry.val == digest)
}

pub fn split_html_space_chars(s: &str) -> Filter<Split<'_, StaticCharVec>, fn(&&str) -> bool> {
    fn not_empty(&split: &&str) -> bool {
        !split.is_empty()
    }
    s.split(HTML_SPACE_CHARACTERS)
        .filter(not_empty as fn(&&str) -> bool)
}
