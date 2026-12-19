use std::collections::VecDeque;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitInvocation {
    pub subcommand: String,
    pub args: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DetailedGitInvocation {
    pub subcommand: String,
    pub args: Vec<String>,
    pub chdirs: Vec<String>,
    pub config_overrides: Vec<(String, String)>,
    pub env_hooks_override: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Word(String),
    Redir,
    Sep,
}

struct PendingHeredoc {
    tag: String,
    strip_tabs: bool,
}

const MAX_RECURSION_DEPTH: usize = 6;

const GLOBAL_VALUE_FLAGS: &[&str] = &[
    "-C",
    "-c",
    "--git-dir",
    "--work-tree",
    "--namespace",
    "--exec-path",
    "--attr-source",
    "--config-env",
    "--super-prefix",
];

pub fn git_invocations(command: &str) -> Vec<GitInvocation> {
    detailed_git_invocations(command)
        .into_iter()
        .map(|inv| GitInvocation {
            subcommand: inv.subcommand,
            args: inv.args,
        })
        .collect()
}

pub(crate) fn detailed_git_invocations(command: &str) -> Vec<DetailedGitInvocation> {
    let mut out = Vec::new();
    collect_git_invocations(command, 0, &[], &mut out);
    out
}

fn collect_git_invocations(
    command: &str,
    depth: usize,
    inherited_chdirs: &[String],
    out: &mut Vec<DetailedGitInvocation>,
) {
    if depth > MAX_RECURSION_DEPTH {
        return;
    }
    let stripped = strip_heredocs(command);
    let (tokens, embedded_cmds) = tokenize(&stripped);

    let mut current_chdirs: Vec<String> = inherited_chdirs.to_vec();

    for segment in tokens.split(|tok| matches!(tok, Token::Sep)) {
        let words = strip_redirections(segment);
        if words.is_empty() {
            continue;
        }
        analyze_segment(&words, depth, &mut current_chdirs, out);
    }

    for embedded in embedded_cmds {
        collect_git_invocations(&embedded, depth + 1, &current_chdirs, out);
    }
}

fn strip_redirections(segment: &[Token]) -> Vec<String> {
    let mut words = Vec::with_capacity(segment.len());
    let mut idx = 0;
    while let Some(tok) = segment.get(idx) {
        match tok {
            Token::Redir => {
                // Skip the redirection operator and its target word (if present).
                if matches!(segment.get(idx + 1), Some(Token::Word(_))) {
                    idx += 2;
                } else {
                    idx += 1;
                }
            }
            Token::Word(w) => {
                words.push(w.clone());
                idx += 1;
            }
            Token::Sep => {
                idx += 1;
            }
        }
    }
    words
}

fn analyze_segment(
    words: &[String],
    depth: usize,
    current_chdirs: &mut Vec<String>,
    out: &mut Vec<DetailedGitInvocation>,
) {
    let mut idx = 0;
    let mut seg_chdirs: Vec<String> = current_chdirs.clone();
    let mut env_hooks_override = false;

    loop {
        let Some(word) = words.get(idx) else {
            return;
        };

        if let Some((key, val)) = split_env_assignment(word) {
            if is_git_config_hooks_env(key, val) {
                env_hooks_override = true;
            }
            idx += 1;
            continue;
        }

        let base = basename(word);
        match base {
            "cd" => {
                if let Some(dir) = extract_cd_target(&words[idx + 1..]) {
                    current_chdirs.push(dir);
                }
                return;
            }
            "nohup" | "time" | "builtin" => {
                idx += 1;
                continue;
            }
            "command" => {
                idx += 1;
                while let Some(arg) = words.get(idx) {
                    if arg == "--" {
                        idx += 1;
                        break;
                    }
                    if matches!(arg.as_str(), "-p" | "-v" | "-V") {
                        idx += 1;
                    } else {
                        break;
                    }
                }
                continue;
            }
            "exec" => {
                idx += 1;
                while let Some(arg) = words.get(idx) {
                    if arg == "--" {
                        idx += 1;
                        break;
                    }
                    if arg == "-a" {
                        idx += 2;
                    } else if matches!(arg.as_str(), "-c" | "-l") {
                        idx += 1;
                    } else {
                        break;
                    }
                }
                continue;
            }
            "env" => {
                idx += 1;
                while let Some(arg) = words.get(idx) {
                    if arg == "--" {
                        idx += 1;
                        break;
                    }
                    if let Some((key, val)) = split_env_assignment(arg) {
                        if is_git_config_hooks_env(key, val) {
                            env_hooks_override = true;
                        }
                        idx += 1;
                        continue;
                    }
                    if matches!(arg.as_str(), "-u" | "--unset" | "-S" | "--split-string") {
                        idx += 2;
                        continue;
                    }
                    if arg == "-C" || arg == "--chdir" {
                        if let Some(dir) = words.get(idx + 1) {
                            seg_chdirs.push(dir.clone());
                        }
                        idx += 2;
                        continue;
                    }
                    if let Some(dir) = arg
                        .strip_prefix("--chdir=")
                        .or_else(|| arg.strip_prefix("-C").filter(|s| !s.is_empty()))
                    {
                        seg_chdirs.push(dir.to_owned());
                        idx += 1;
                        continue;
                    }
                    if arg.starts_with('-') {
                        idx += 1;
                        continue;
                    }
                    break;
                }
                continue;
            }
            "nice" => {
                idx += 1;
                while let Some(arg) = words.get(idx) {
                    if arg == "--" {
                        idx += 1;
                        break;
                    }
                    if arg == "-n" || arg == "--adjustment" {
                        idx += 2;
                    } else if arg.starts_with('-') {
                        idx += 1;
                    } else {
                        break;
                    }
                }
                continue;
            }
            "timeout" => {
                idx += 1;
                while let Some(arg) = words.get(idx) {
                    if arg == "--" {
                        idx += 1;
                        break;
                    }
                    if matches!(arg.as_str(), "-k" | "--kill-after" | "-s" | "--signal") {
                        idx += 2;
                    } else if arg.starts_with('-') {
                        idx += 1;
                    } else {
                        break;
                    }
                }
                // Skip duration positional argument.
                if words.get(idx).is_some() {
                    idx += 1;
                }
                continue;
            }
            "sudo" => {
                idx += 1;
                while let Some(arg) = words.get(idx) {
                    if arg == "--" {
                        idx += 1;
                        break;
                    }
                    if let Some((key, val)) = split_env_assignment(arg) {
                        if is_git_config_hooks_env(key, val) {
                            env_hooks_override = true;
                        }
                        idx += 1;
                        continue;
                    }
                    if matches!(
                        arg.as_str(),
                        "-u" | "-g" | "-C" | "-D" | "-h" | "-p" | "-r" | "-t" | "-U" | "-T"
                    ) {
                        if arg == "-D"
                            && let Some(dir) = words.get(idx + 1)
                        {
                            seg_chdirs.push(dir.clone());
                        }
                        idx += 2;
                    } else if arg.starts_with('-') {
                        idx += 1;
                    } else {
                        break;
                    }
                }
                continue;
            }
            "sh" | "bash" | "zsh" | "dash" => {
                if let Some(script) = extract_shell_c_script(&words[idx + 1..]) {
                    collect_git_invocations(script, depth + 1, &seg_chdirs, out);
                }
                return;
            }
            "eval" => {
                let joined = words[idx + 1..].join(" ");
                if !joined.trim().is_empty() {
                    collect_git_invocations(&joined, depth + 1, &seg_chdirs, out);
                }
                return;
            }
            "git" => {
                if let Some(inv) =
                    extract_git_invocation(&words[idx + 1..], &seg_chdirs, env_hooks_override)
                {
                    let alias_expansion = find_matching_alias(&inv);
                    let inv_chdirs = inv.chdirs.clone();
                    let inv_overrides = inv.config_overrides.clone();
                    let inv_env_hooks = inv.env_hooks_override;
                    let trailing_args = inv.args.clone();
                    out.push(inv);

                    if let Some(alias_val) = alias_expansion {
                        expand_alias(
                            &alias_val,
                            &trailing_args,
                            depth,
                            &inv_chdirs,
                            &inv_overrides,
                            inv_env_hooks,
                            out,
                        );
                    }
                }
                return;
            }
            _ => return,
        }
    }
}

fn find_matching_alias(inv: &DetailedGitInvocation) -> Option<String> {
    let sub_lower = inv.subcommand.to_ascii_lowercase();
    let mut matched = None;
    for (k, v) in &inv.config_overrides {
        let lower = k.to_ascii_lowercase();
        if let Some(name) = lower.strip_prefix("alias.")
            && name == sub_lower
        {
            matched = Some(v.clone());
        }
    }
    matched
}

fn expand_alias(
    alias_val: &str,
    trailing_args: &[String],
    depth: usize,
    chdirs: &[String],
    config_overrides: &[(String, String)],
    env_hooks_override: bool,
    out: &mut Vec<DetailedGitInvocation>,
) {
    if depth >= MAX_RECURSION_DEPTH {
        return;
    }
    if let Some(shell_cmd) = alias_val.strip_prefix('!') {
        collect_git_invocations(shell_cmd, depth + 1, chdirs, out);
        return;
    }
    let (tokens, _) = tokenize(alias_val);
    let mut words = strip_redirections(&tokens);
    words.extend(trailing_args.iter().cloned());
    if let Some(mut expanded) = extract_git_invocation(&words, chdirs, env_hooks_override) {
        expanded
            .config_overrides
            .extend(config_overrides.iter().cloned());
        out.push(expanded);
    }
}

fn basename(token: &str) -> &str {
    token.rsplit('/').next().unwrap_or(token)
}

fn split_env_assignment(word: &str) -> Option<(&str, &str)> {
    let (key, val) = word.split_once('=')?;
    let mut bytes = key.bytes();
    let first = bytes.next()?;
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return None;
    }
    if bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        Some((key, val))
    } else {
        None
    }
}

fn is_git_config_hooks_env(key: &str, val: &str) -> bool {
    let lower_val = val.to_ascii_lowercase();
    if key == "GIT_CONFIG_PARAMETERS" && lower_val.contains("hookspath") {
        return true;
    }
    if key.starts_with("GIT_CONFIG_KEY_") && lower_val == "core.hookspath" {
        return true;
    }
    false
}

fn extract_cd_target(args: &[String]) -> Option<String> {
    let mut idx = 0;
    while let Some(arg) = args.get(idx) {
        if arg == "--" {
            idx += 1;
            break;
        }
        if matches!(arg.as_str(), "-L" | "-P" | "-e" | "-@") {
            idx += 1;
        } else {
            break;
        }
    }
    let target = args.get(idx)?;
    if target.is_empty() || target == "-" {
        None
    } else {
        Some(target.clone())
    }
}

fn extract_shell_c_script(args: &[String]) -> Option<&str> {
    let mut idx = 0;
    while let Some(arg) = args.get(idx) {
        if arg == "--" {
            return None;
        }
        if arg == "-c" {
            return args.get(idx + 1).map(String::as_str);
        }
        if arg.starts_with('-') && !arg.starts_with("--") && arg[1..].contains('c') {
            return args.get(idx + 1).map(String::as_str);
        }
        if arg.starts_with('-') {
            idx += 1;
        } else {
            return None;
        }
    }
    None
}

fn extract_git_invocation(
    rest: &[String],
    inherited_chdirs: &[String],
    env_hooks_override: bool,
) -> Option<DetailedGitInvocation> {
    let mut chdirs = inherited_chdirs.to_vec();
    let mut config_overrides = Vec::new();
    let mut idx = 0;

    while let Some(tok) = rest.get(idx) {
        if tok == "-C" {
            if let Some(dir) = rest.get(idx + 1) {
                chdirs.push(dir.clone());
            }
            idx += 2;
            continue;
        }
        if let Some(dir) = tok.strip_prefix("-C").filter(|s| !s.is_empty()) {
            chdirs.push(dir.to_owned());
            idx += 1;
            continue;
        }
        if tok == "-c" {
            if let Some(kv) = rest.get(idx + 1) {
                push_config_override(&mut config_overrides, kv);
            }
            idx += 2;
            continue;
        }
        if let Some(kv) = tok.strip_prefix("-c").filter(|s| !s.is_empty()) {
            push_config_override(&mut config_overrides, kv);
            idx += 1;
            continue;
        }
        if GLOBAL_VALUE_FLAGS.contains(&tok.as_str()) {
            idx += 2;
            continue;
        }
        if tok.starts_with('-') {
            idx += 1;
            continue;
        }
        let args = rest[idx + 1..].to_vec();
        return Some(DetailedGitInvocation {
            subcommand: tok.clone(),
            args,
            chdirs,
            config_overrides,
            env_hooks_override,
        });
    }
    None
}

fn push_config_override(out: &mut Vec<(String, String)>, kv: &str) {
    if let Some((k, v)) = kv.split_once('=') {
        out.push((k.trim().to_owned(), v.to_owned()));
    } else {
        out.push((kv.trim().to_owned(), String::new()));
    }
}

fn strip_heredocs(command: &str) -> String {
    let mut out: Vec<u8> = Vec::with_capacity(command.len());
    let mut pending: VecDeque<PendingHeredoc> = VecDeque::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut arith_depth: usize = 0;
    let mut first_line = true;

    for line in command.split('\n') {
        if !first_line {
            out.push(b'\n');
        }
        first_line = false;

        if let Some(front) = pending.front() {
            let no_cr = line.trim_end_matches('\r');
            let candidate = if front.strip_tabs {
                no_cr.trim_start_matches('\t')
            } else {
                no_cr
            };
            if candidate == front.tag {
                pending.pop_front();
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
                b'$' if bytes.get(i + 1) == Some(&b'(') && bytes.get(i + 2) == Some(&b'(') => {
                    out.extend_from_slice(b"$((");
                    arith_depth += 1;
                    word_start = true;
                    i += 3;
                }
                b'(' if bytes.get(i + 1) == Some(&b'(') => {
                    out.extend_from_slice(b"((");
                    arith_depth += 1;
                    word_start = true;
                    i += 2;
                }
                b')' if bytes.get(i + 1) == Some(&b')') && arith_depth > 0 => {
                    out.extend_from_slice(b"))");
                    arith_depth -= 1;
                    word_start = true;
                    i += 2;
                }
                b'<' if bytes.get(i + 1) == Some(&b'<') => {
                    if arith_depth > 0 || bytes.get(i + 2) == Some(&b'<') {
                        while bytes.get(i) == Some(&b'<') {
                            out.push(b'<');
                            i += 1;
                        }
                        word_start = false;
                    } else if let Some((consumed, hd)) = parse_heredoc_marker(&bytes[i..]) {
                        pending.push_back(hd);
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

fn parse_heredoc_marker(bytes: &[u8]) -> Option<(usize, PendingHeredoc)> {
    if bytes.len() < 3 || bytes[0] != b'<' || bytes[1] != b'<' {
        return None;
    }
    let mut i = 2;
    let strip_tabs = if bytes.get(i) == Some(&b'-') {
        i += 1;
        true
    } else {
        false
    };
    while matches!(bytes.get(i), Some(b' ' | b'\t')) {
        i += 1;
    }

    let mut tag = Vec::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;

    while let Some(&b) = bytes.get(i) {
        if in_single {
            if b == b'\'' {
                in_single = false;
            } else {
                tag.push(b);
            }
            i += 1;
            continue;
        }
        if in_double {
            if escaped {
                tag.push(b);
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_double = false;
            } else {
                tag.push(b);
            }
            i += 1;
            continue;
        }
        if escaped {
            tag.push(b);
            escaped = false;
            i += 1;
            continue;
        }
        match b {
            b' ' | b'\t' | b'\r' | b'\n' | b';' | b'|' | b'&' | b'(' | b')' | b'<' | b'>' => {
                break;
            }
            b'\'' => {
                in_single = true;
                i += 1;
            }
            b'"' => {
                in_double = true;
                i += 1;
            }
            b'\\' => {
                escaped = true;
                i += 1;
            }
            _ => {
                tag.push(b);
                i += 1;
            }
        }
    }

    if in_single || in_double || escaped || tag.is_empty() {
        return None;
    }
    let tag_str = String::from_utf8(tag).ok()?;
    Some((
        i,
        PendingHeredoc {
            tag: tag_str,
            strip_tabs,
        },
    ))
}

fn tokenize(input: &str) -> (Vec<Token>, Vec<String>) {
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;
    let mut tokens = Vec::new();
    let mut embedded = Vec::new();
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
            } else if ch == '$' && chars.get(i + 1) == Some(&'(') && chars.get(i + 2) != Some(&'(')
            {
                if let Some((next_i, sub)) = extract_dollar_paren(&chars, i) {
                    embedded.push(sub);
                    i = next_i;
                } else {
                    current.push(ch);
                    i += 1;
                }
            } else if ch == '`' {
                if let Some((next_i, sub)) = extract_backtick(&chars, i, true) {
                    embedded.push(sub);
                    i = next_i;
                } else {
                    current.push(ch);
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
                if chars.get(i + 1) == Some(&'>') {
                    flush_word(&mut tokens, &mut current, &mut in_word);
                    tokens.push(Token::Redir);
                    if chars.get(i + 2) == Some(&'>') {
                        i += 3;
                    } else {
                        i += 2;
                    }
                } else {
                    flush_word(&mut tokens, &mut current, &mut in_word);
                    tokens.push(Token::Sep);
                    if chars.get(i + 1) == Some(&'&') {
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
            }
            '>' | '<' => {
                flush_non_fd_word(&mut tokens, &mut current, &mut in_word);
                tokens.push(Token::Redir);
                let next = chars.get(i + 1).copied();
                if ch == '<' && next == Some('<') && chars.get(i + 2) == Some(&'<') {
                    i += 3;
                } else if (ch == '>' && matches!(next, Some('>' | '&' | '|')))
                    || (ch == '<' && matches!(next, Some('<' | '&' | '>')))
                {
                    i += 2;
                } else {
                    i += 1;
                }
            }
            '|' => {
                flush_word(&mut tokens, &mut current, &mut in_word);
                tokens.push(Token::Sep);
                if chars.get(i + 1) == Some(&'|') || chars.get(i + 1) == Some(&'&') {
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
        return (fallback_tokenize(input), embedded);
    }

    flush_word(&mut tokens, &mut current, &mut in_word);
    (tokens, embedded)
}

fn extract_dollar_paren(chars: &[char], start: usize) -> Option<(usize, String)> {
    // chars[start] == '$', chars[start + 1] == '('
    let mut i = start + 2;
    let mut depth = 1usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut body = String::new();

    while i < chars.len() {
        let ch = chars[i];
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            body.push(ch);
            i += 1;
            continue;
        }
        if escaped {
            body.push(ch);
            escaped = false;
            i += 1;
            continue;
        }
        if ch == '\\' {
            body.push(ch);
            escaped = true;
            i += 1;
            continue;
        }
        if in_double {
            if ch == '"' {
                in_double = false;
            }
            body.push(ch);
            i += 1;
            continue;
        }
        match ch {
            '\'' => {
                in_single = true;
                body.push(ch);
            }
            '"' => {
                in_double = true;
                body.push(ch);
            }
            '(' => {
                depth += 1;
                body.push(ch);
            }
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some((i + 1, body));
                }
                body.push(ch);
            }
            _ => body.push(ch),
        }
        i += 1;
    }
    None
}

fn extract_backtick(chars: &[char], start: usize, in_double: bool) -> Option<(usize, String)> {
    let mut i = start + 1;
    let mut body = String::new();
    while i < chars.len() {
        let ch = chars[i];
        if ch == '\\'
            && let Some(&next) = chars.get(i + 1)
        {
            if matches!(next, '$' | '`' | '\\') || (in_double && next == '"') {
                body.push(next);
            } else {
                body.push('\\');
                body.push(next);
            }
            i += 2;
            continue;
        }
        if ch == '`' {
            return Some((i + 1, body));
        }
        body.push(ch);
        i += 1;
    }
    None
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
                if chars.get(i + 1) == Some(&'>') {
                    flush_word(&mut tokens, &mut current, &mut in_word);
                    tokens.push(Token::Redir);
                    if chars.get(i + 2) == Some(&'>') {
                        i += 3;
                    } else {
                        i += 2;
                    }
                } else {
                    flush_word(&mut tokens, &mut current, &mut in_word);
                    tokens.push(Token::Sep);
                    if chars.get(i + 1) == Some(&'&') {
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
            }
            '>' | '<' => {
                flush_non_fd_word(&mut tokens, &mut current, &mut in_word);
                tokens.push(Token::Redir);
                let next = chars.get(i + 1).copied();
                if ch == '<' && next == Some('<') && chars.get(i + 2) == Some(&'<') {
                    i += 3;
                } else if (ch == '>' && matches!(next, Some('>' | '&' | '|')))
                    || (ch == '<' && matches!(next, Some('<' | '&' | '>')))
                {
                    i += 2;
                } else {
                    i += 1;
                }
            }
            '|' => {
                flush_word(&mut tokens, &mut current, &mut in_word);
                tokens.push(Token::Sep);
                if chars.get(i + 1) == Some(&'|') || chars.get(i + 1) == Some(&'&') {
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

fn flush_non_fd_word(tokens: &mut Vec<Token>, current: &mut String, in_word: &mut bool) {
    if *in_word {
        let is_fd = !current.is_empty() && current.bytes().all(|b| b.is_ascii_digit());
        if is_fd {
            current.clear();
        } else {
            tokens.push(Token::Word(std::mem::take(current)));
        }
        *in_word = false;
    }
}
