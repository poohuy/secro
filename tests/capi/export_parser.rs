/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

// Strict Rust export scanner shared by `tests/capi/build.rs` and
// `tests/capi/tests/c_api_coverage.rs`.
//
// It tokenizes Rust source (ignoring comments and literals where appropriate),
// recognizes both `#[unsafe(no_mangle)]`/`#[no_mangle]` and
// `#[unsafe(export_name = "servo_...")]`/`#[export_name = ...]`, and fails
// closed on unrecognized constructs such as macro-generated exports.

use std::collections::BTreeSet;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Token {
    Ident(String),
    StringLit(String),
    Punct(char),
}

fn is_ident_start(character: char) -> bool {
    character == '_' || character.is_alphabetic()
}

fn is_ident_continue(character: char) -> bool {
    character == '_' || character.is_alphanumeric()
}

fn tokenize(source: &str) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut chars = source.chars().peekable();
    while let Some(character) = chars.next() {
        if character.is_whitespace() {
            continue;
        }
        if character == '/' && chars.peek() == Some(&'/') {
            for next in chars.by_ref() {
                if next == '\n' {
                    break;
                }
            }
            continue;
        }
        if character == '/' && chars.peek() == Some(&'*') {
            chars.next();
            let mut depth = 1usize;
            let mut previous = '\0';
            for next in chars.by_ref() {
                if previous == '/' && next == '*' {
                    depth += 1;
                } else if previous == '*' && next == '/' {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                previous = next;
            }
            continue;
        }
        // Raw string literals: r"...", r#"..."#, br#"..."#. Only treat a
        // leading `r`/`b` as a prefix when the lookahead actually reaches a
        // quote after optional `#`s, so identifiers such as `break` or `read`
        // tokenize normally.
        let is_byte_raw_candidate = character == 'b' && chars.peek() == Some(&'r');
        if character == 'r' || is_byte_raw_candidate {
            let mut lookahead = chars.clone();
            if is_byte_raw_candidate {
                lookahead.next();
            }
            let mut hashes = 0usize;
            while lookahead.peek() == Some(&'#') {
                lookahead.next();
                hashes += 1;
            }
            if lookahead.peek() == Some(&'"') {
                if is_byte_raw_candidate {
                    chars.next();
                }
                for _ in 0..hashes {
                    chars.next();
                }
                chars.next();
                let mut content = String::new();
                let mut terminated = false;
                while let Some(next) = chars.next() {
                    if next == '"' {
                        let mut seen = 0usize;
                        while seen < hashes && chars.peek() == Some(&'#') {
                            chars.next();
                            seen += 1;
                        }
                        if seen == hashes {
                            terminated = true;
                            break;
                        }
                        content.push('"');
                        for _ in 0..seen {
                            content.push('#');
                        }
                    } else {
                        content.push(next);
                    }
                }
                assert!(terminated, "unterminated raw string literal");
                tokens.push(Token::StringLit(content));
                continue;
            }
        }
        // Byte string / normal string literal.
        if character == 'b' && chars.peek() == Some(&'"') {
            chars.next();
            tokens.push(Token::StringLit(read_quoted_string(&mut chars)));
            continue;
        }
        if character == '"' {
            tokens.push(Token::StringLit(read_quoted_string(&mut chars)));
            continue;
        }
        // Char literal or lifetime. Only skip actual char literals so braces or
        // quotes inside them cannot confuse the token stream.
        if character == '\'' {
            let mut lookahead = chars.clone();
            let literal = match lookahead.next() {
                Some('\\') => match lookahead.next() {
                    Some('u') => {
                        if lookahead.next() == Some('{') {
                            for next in lookahead.by_ref() {
                                if next == '}' {
                                    break;
                                }
                            }
                            lookahead.next() == Some('\'')
                        } else {
                            false
                        }
                    },
                    Some('x') => {
                        lookahead.next();
                        lookahead.next();
                        lookahead.next() == Some('\'')
                    },
                    Some(_) => lookahead.next() == Some('\''),
                    None => false,
                },
                Some(_) => lookahead.next() == Some('\''),
                None => false,
            };
            if literal {
                chars.next(); // opening quote
                if chars.next() == Some('\\') {
                    match chars.next() {
                        Some('u') => {
                            for next in chars.by_ref() {
                                if next == '}' {
                                    break;
                                }
                            }
                            chars.next(); // closing quote
                        },
                        Some('x') => {
                            chars.next();
                            chars.next();
                            chars.next(); // closing quote
                        },
                        Some(_) => {
                            chars.next(); // closing quote
                        },
                        None => {},
                    }
                } else {
                    chars.next(); // closing quote
                }
                tokens.push(Token::Punct('\''));
            } else {
                // Lifetime: keep as punctuation; the following identifier is
                // tokenized normally.
                tokens.push(Token::Punct('\''));
            }
            continue;
        }
        if is_ident_start(character) {
            let mut ident = String::new();
            ident.push(character);
            while let Some(&next) = chars.peek() {
                if is_ident_continue(next) {
                    chars.next();
                    ident.push(next);
                } else {
                    break;
                }
            }
            tokens.push(Token::Ident(ident));
            continue;
        }
        if character.is_ascii_digit() {
            // Numbers are not needed by the export scanner.
            while let Some(&next) = chars.peek() {
                if next.is_ascii_alphanumeric() || next == '_' || next == '.' {
                    chars.next();
                } else {
                    break;
                }
            }
            continue;
        }
        tokens.push(Token::Punct(character));
    }
    tokens
}

fn read_quoted_string(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> String {
    let mut content = String::new();
    let mut escaped = false;
    for next in chars.by_ref() {
        if escaped {
            content.push(next);
            escaped = false;
            continue;
        }
        if next == '\\' {
            escaped = true;
            continue;
        }
        if next == '"' {
            return content;
        }
        content.push(next);
    }
    panic!("unterminated string literal");
}

fn find_matching(tokens: &[Token], start: usize, open: char, close: char) -> usize {
    let mut depth = 0usize;
    for (index, token) in tokens.iter().enumerate().skip(start) {
        if *token == Token::Punct(open) {
            depth += 1;
        } else if *token == Token::Punct(close) {
            depth -= 1;
            if depth == 0 {
                return index;
            }
        }
    }
    panic!("unbalanced {open}{close} in Rust source");
}

fn attribute_export_info(contents: &[Token], context: &str) -> (bool, Option<String>) {
    let has_no_mangle = contents
        .iter()
        .any(|token| matches!(token, Token::Ident(name) if name == "no_mangle"));
    let mut export_name = None;
    for (index, token) in contents.iter().enumerate() {
        if matches!(token, Token::Ident(name) if name == "export_name") {
            let Some(Token::Punct('=')) = contents.get(index + 1) else {
                panic!("unsupported export_name attribute syntax in {context}");
            };
            let Some(Token::StringLit(name)) = contents.get(index + 2) else {
                panic!("export_name attribute lacks a string literal in {context}");
            };
            assert!(
                name.starts_with("servo_"),
                "export_name {name:?} does not start with servo_ in {context}"
            );
            assert!(
                export_name.is_none(),
                "multiple export_name attributes in {context}"
            );
            export_name = Some(name.clone());
        }
    }
    (has_no_mangle, export_name)
}

/// Returns the set of exported `servo_*` symbol names defined in `source`.
///
/// Panics if an export attribute appears in an unsupported form (for example
/// inside a macro) so a new export cannot silently bypass coverage gates.
pub fn exported_functions(source: &str, context: &str) -> BTreeSet<String> {
    let tokens = tokenize(source);
    let mut functions = BTreeSet::new();
    let mut index = 0usize;
    while index < tokens.len() {
        // Reject macro-generated attributes/export markers we cannot inspect
        // reliably.
        if matches!(&tokens[index], Token::Ident(name) if name == "macro_rules") {
            let end = find_matching(&tokens, index + 1, '{', '}');
            let macro_body = &tokens[index + 1..=end];
            let mentions_export = macro_body.iter().any(|token| {
                matches!(token, Token::Ident(name) if name == "no_mangle" || name == "export_name")
            });
            assert!(
                !mentions_export,
                "macro-generated C API exports are not supported in {context}; list exports explicitly"
            );
            index = end + 1;
            continue;
        }

        if tokens[index] != Token::Punct('#') {
            if matches!(&tokens[index], Token::Ident(name) if name == "no_mangle" || name == "export_name")
            {
                panic!("unexpected `no_mangle`/`export_name` token in {context}");
            }
            index += 1;
            continue;
        }

        let mut cursor = index + 1;
        if tokens.get(cursor) == Some(&Token::Punct('!')) {
            cursor += 1;
        }
        if tokens.get(cursor) != Some(&Token::Punct('[')) {
            index += 1;
            continue;
        }
        let end = find_matching(&tokens, cursor, '[', ']');
        let (mut pending_no_mangle, mut pending_export_name) =
            attribute_export_info(&tokens[cursor + 1..end], context);
        cursor = end + 1;

        // Consume adjacent attributes belonging to the same item.
        loop {
            while cursor < tokens.len() && tokens[cursor] != Token::Punct('#') {
                break;
            }
            if cursor >= tokens.len() || tokens[cursor] != Token::Punct('#') {
                break;
            }
            let mut attribute_cursor = cursor + 1;
            if tokens.get(attribute_cursor) == Some(&Token::Punct('!')) {
                attribute_cursor += 1;
            }
            if tokens.get(attribute_cursor) != Some(&Token::Punct('[')) {
                break;
            }
            let attribute_end = find_matching(&tokens, attribute_cursor, '[', ']');
            let (no_mangle, export_name) =
                attribute_export_info(&tokens[attribute_cursor + 1..attribute_end], context);
            pending_no_mangle |= no_mangle;
            if export_name.is_some() {
                assert!(
                    pending_export_name.is_none(),
                    "multiple export names for one item in {context}"
                );
                pending_export_name = export_name;
            }
            cursor = attribute_end + 1;
        }

        if pending_no_mangle || pending_export_name.is_some() {
            let mut seen_pub = false;
            let mut seen_extern = false;
            let mut seen_c_abi = false;
            let mut function_name = None;
            while cursor < tokens.len() {
                match &tokens[cursor] {
                    Token::Ident(name) if name == "pub" => {
                        seen_pub = true;
                        cursor += 1;
                    },
                    Token::Ident(name)
                        if name == "unsafe" || name == "const" || name == "async" =>
                    {
                        cursor += 1;
                    },
                    Token::Ident(name) if name == "extern" => {
                        seen_extern = true;
                        cursor += 1;
                        if let Some(Token::StringLit(abi)) = tokens.get(cursor) {
                            if abi == "C" {
                                seen_c_abi = true;
                            }
                            cursor += 1;
                        }
                    },
                    Token::Ident(name) if name == "fn" => {
                        cursor += 1;
                        if let Some(Token::Ident(name)) = tokens.get(cursor) {
                            function_name = Some(name.clone());
                            cursor += 1;
                        } else {
                            panic!("exported fn has no name in {context}");
                        }
                        break;
                    },
                    _ => {
                        panic!(
                            "export attribute is not attached to a `pub extern \"C\" fn` in {context} near token {cursor}"
                        );
                    },
                }
            }
            assert!(seen_pub, "exported function is not `pub` in {context}");
            assert!(
                seen_extern && seen_c_abi,
                "exported function is not `extern \"C\"` in {context}"
            );
            let name = function_name.unwrap_or_else(|| {
                panic!("export attribute has no function in {context}");
            });
            let symbol = pending_export_name.unwrap_or(name);
            assert!(
                symbol.starts_with("servo_"),
                "exported symbol {symbol:?} does not start with servo_ in {context}"
            );
            assert!(
                functions.insert(symbol.clone()),
                "duplicate C API export {symbol} in {context}"
            );
            // Skip the function body so tokens inside the body are not
            // mistaken for top-level items.
            while cursor < tokens.len() && tokens[cursor] != Token::Punct('{') {
                if tokens[cursor] == Token::Punct(';') {
                    break;
                }
                cursor += 1;
            }
            if cursor < tokens.len() && tokens[cursor] == Token::Punct('{') {
                cursor = find_matching(&tokens, cursor, '{', '}') + 1;
            }
        }
        index = cursor.max(index + 1);
    }
    functions
}
