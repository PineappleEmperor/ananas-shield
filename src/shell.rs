use std::collections::VecDeque;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitInvocation {
    pub subcommand: String,
    pub args: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Word(String),
    Sep,
}

const GLOBAL_VALUE_FLAGS: &[&str] = &[
    "-C",
    "-c",
    "--git-dir",
    "--work-tree",
    "--namespace",
    "--exec-path",
];

pub fn git_invocations(command: &str) -> Vec<GitInvocation> {
    let stripped = strip_heredocs(command);
    let tokens = tokenize(&stripped);
    let mut invocations = Vec::new();

    for segment in tokens.split(|tok| matches!(tok, Token::Sep)) {
        if segment.is_empty() {
            continue;
        }
        for (idx, tok) in segment.iter().enumerate() {
            let Token::Word(word) = tok else {
                continue;
            };
            if !is_git_binary(word) {
                continue;
            }
            if let Some(inv) = extract_git_invocation(&segment[idx + 1..]) {
                invocations.push(inv);
            }
            break;
        }
    }

    invocations
}

fn is_git_binary(token: &str) -> bool {
    token.rsplit('/').next() == Some("git")
}

fn extract_git_invocation(rest: &[Token]) -> Option<GitInvocation> {
    let mut idx = 0;
    while let Some(Token::Word(tok)) = rest.get(idx) {
        if GLOBAL_VALUE_FLAGS.contains(&tok.as_str()) {
            idx += 2;
            continue;
        }
        if tok.starts_with('-') {
            idx += 1;
            continue;
        }
        let args = rest[idx + 1..]
            .iter()
            .filter_map(|t| match t {
                Token::Word(w) => Some(w.clone()),
                Token::Sep => None,
            })
            .collect();
        return Some(GitInvocation {
            subcommand: tok.clone(),
            args,
        });
    }
    None
}

fn strip_heredocs(command: &str) -> String {
    let mut out: Vec<u8> = Vec::with_capacity(command.len());
    let mut pending_tags: VecDeque<String> = VecDeque::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut first_line = true;

    for line in command.split('\n') {
        if !first_line {
            out.push(b'\n');
        }
        first_line = false;

        if !pending_tags.is_empty() {
            let candidate = line.trim_end_matches('\r').trim_start_matches([' ', '\t']);
            if pending_tags.front().is_some_and(|tag| candidate == tag) {
                pending_tags.pop_front();
            }
            out.push(b' ');
            continue;
        }

        let bytes = line.as_bytes();
        let mut i = 0;
        let mut escaped = false;
        let mut word_start = true;

        while i < bytes.len() {
            let b = bytes[i];
            if in_single {
                out.push(b);
                if b == b'\'' {
                    in_single = false;
                    word_start = false;
                }
                i += 1;
                continue;
            }
            if in_double {
                out.push(b);
                if escaped {
                    escaped = false;
                } else if b == b'\\' {
                    escaped = true;
                } else if b == b'"' {
                    in_double = false;
                    word_start = false;
                }
                i += 1;
                continue;
            }
            if escaped {
                out.push(b);
                escaped = false;
                word_start = false;
                i += 1;
                continue;
            }

            match b {
                b'\\' => {
                    out.push(b);
                    escaped = true;
                    word_start = false;
                    i += 1;
                }
                b'\'' => {
                    out.push(b);
                    in_single = true;
                    word_start = false;
                    i += 1;
                }
                b'"' => {
                    out.push(b);
                    in_double = true;
                    word_start = false;
                    i += 1;
                }
                b'#' if word_start => {
                    out.extend_from_slice(&bytes[i..]);
                    break;
                }
                b'<' if bytes.get(i + 1) == Some(&b'<') => {
                    if bytes.get(i + 2) == Some(&b'<') {
                        while bytes.get(i) == Some(&b'<') {
                            out.push(b'<');
                            i += 1;
                        }
                        word_start = false;
                    } else if let Some((consumed, tag)) = parse_heredoc_marker(&bytes[i..]) {
                        pending_tags.push_back(tag);
                        out.push(b' ');
                        i += consumed;
                        word_start = true;
                    } else {
                        out.extend_from_slice(b"<<");
                        i += 2;
                        word_start = false;
                    }
                }
                b' ' | b'\t' | b'\r' | b';' | b'|' | b'&' | b'(' | b')' => {
                    out.push(b);
                    word_start = true;
                    i += 1;
                }
                _ => {
                    out.push(b);
                    word_start = false;
                    i += 1;
                }
            }
        }
    }

    String::from_utf8(out).unwrap_or_else(|_| command.to_owned())
}

fn parse_heredoc_marker(bytes: &[u8]) -> Option<(usize, String)> {
    if bytes.len() < 3 || bytes[0] != b'<' || bytes[1] != b'<' {
        return None;
    }
    let mut i = 2;
    if bytes.get(i) == Some(&b'-') {
        i += 1;
    }
    while matches!(bytes.get(i), Some(b' ' | b'\t')) {
        i += 1;
    }

    let quote = match bytes.get(i) {
        Some(q @ (b'\'' | b'"')) => {
            i += 1;
            Some(*q)
        }
        Some(b'\\') => {
            i += 1;
            None
        }
        _ => None,
    };

    let start = i;
    let first = *bytes.get(i)?;
    if !is_ident_start(first) {
        return None;
    }
    i += 1;
    while let Some(&b) = bytes.get(i) {
        if is_ident_continue(b) {
            i += 1;
        } else {
            break;
        }
    }
    let tag = std::str::from_utf8(&bytes[start..i]).ok()?.to_owned();

    if let Some(q) = quote {
        if bytes.get(i) != Some(&q) {
            return None;
        }
        i += 1;
    }

    Some((i, tag))
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn tokenize(input: &str) -> Vec<Token> {
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_word = false;
    let mut in_single = false;
    let mut in_double = false;

    while i < chars.len() {
        let ch = chars[i];
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                current.push(ch);
            }
            i += 1;
            continue;
        }

        if in_double {
            if ch == '\\' {
                if let Some(&next) = chars.get(i + 1) {
                    if next == '\n' {
                        i += 2;
                        continue;
                    }
                    if matches!(next, '"' | '\\' | '$' | '`') {
                        current.push(next);
                    } else {
                        current.push('\\');
                        current.push(next);
                    }
                    i += 2;
                } else {
                    current.push('\\');
                    i += 1;
                }
            } else if ch == '"' {
                in_double = false;
                i += 1;
            } else {
                current.push(ch);
                i += 1;
            }
            continue;
        }

        match ch {
            '\\' => {
                if let Some(&next) = chars.get(i + 1) {
                    if next == '\n' {
                        i += 2;
                        continue;
                    }
                    current.push(next);
                    in_word = true;
                    i += 2;
                } else {
                    current.push('\\');
                    in_word = true;
                    i += 1;
                }
            }
            '\'' => {
                in_single = true;
                in_word = true;
                i += 1;
            }
            '"' => {
                in_double = true;
                in_word = true;
                i += 1;
            }
            ' ' | '\t' | '\r' => {
                flush_word(&mut tokens, &mut current, &mut in_word);
                i += 1;
            }
            '\n' | ';' | '(' | ')' | '`' => {
                flush_word(&mut tokens, &mut current, &mut in_word);
                tokens.push(Token::Sep);
                i += 1;
            }
            '&' => {
                flush_word(&mut tokens, &mut current, &mut in_word);
                tokens.push(Token::Sep);
                if chars.get(i + 1) == Some(&'&') {
                    i += 2;
                } else {
                    i += 1;
                }
            }
            '|' => {
                flush_word(&mut tokens, &mut current, &mut in_word);
                tokens.push(Token::Sep);
                if chars.get(i + 1) == Some(&'|') {
                    i += 2;
                } else {
                    i += 1;
                }
            }
            '$' if chars.get(i + 1) == Some(&'(') => {
                flush_word(&mut tokens, &mut current, &mut in_word);
                tokens.push(Token::Sep);
                i += 2;
            }
            '#' if !in_word => {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
            }
            _ => {
                current.push(ch);
                in_word = true;
                i += 1;
            }
        }
    }

    if in_single || in_double {
        return fallback_tokenize(input);
    }

    flush_word(&mut tokens, &mut current, &mut in_word);
    tokens
}

fn fallback_tokenize(input: &str) -> Vec<Token> {
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_word = false;

    while i < chars.len() {
        let ch = chars[i];
        match ch {
            ' ' | '\t' | '\r' => {
                flush_word(&mut tokens, &mut current, &mut in_word);
                i += 1;
            }
            '\n' | ';' | '(' | ')' | '`' => {
                flush_word(&mut tokens, &mut current, &mut in_word);
                tokens.push(Token::Sep);
                i += 1;
            }
            '&' => {
                flush_word(&mut tokens, &mut current, &mut in_word);
                tokens.push(Token::Sep);
                if chars.get(i + 1) == Some(&'&') {
                    i += 2;
                } else {
                    i += 1;
                }
            }
            '|' => {
                flush_word(&mut tokens, &mut current, &mut in_word);
                tokens.push(Token::Sep);
                if chars.get(i + 1) == Some(&'|') {
                    i += 2;
                } else {
                    i += 1;
                }
            }
            '$' if chars.get(i + 1) == Some(&'(') => {
                flush_word(&mut tokens, &mut current, &mut in_word);
                tokens.push(Token::Sep);
                i += 2;
            }
            _ => {
                current.push(ch);
                in_word = true;
                i += 1;
            }
        }
    }

    flush_word(&mut tokens, &mut current, &mut in_word);
    tokens
}

fn flush_word(tokens: &mut Vec<Token>, current: &mut String, in_word: &mut bool) {
    if *in_word {
        tokens.push(Token::Word(std::mem::take(current)));
        *in_word = false;
    }
}
