//! Deterministic classification of `run` commands before any model review or user prompt.
//!
//! The model review that used to gate every command was both noisy (a model call, and
//! often a prompt, for every `cargo test` or `git status`) and soft (a destructive
//! command it happened to call SAFE ran unchallenged, and a learned approval could
//! generalize across quoted targets). Classification here is the first gate:
//!
//! - `Safe`: clearly read-only or routine in-project build/test commands. No model
//!   review, no prompt.
//! - `Ask`: destructive or risky commands (deletes, truncating redirects, overwriting
//!   writes, force operations, downloads, privilege changes). Always prompts; neither
//!   a learned approval nor a SAFE model review can bypass it, and approving it is
//!   never learned.
//! - `Review`: everything ambiguous. The caller checks learned approvals, then asks
//!   the model review, then prompts the user.
//!
//! This is a guardrail against accidental damage, not a sandbox: an auto-approved
//! build or test still executes project code (build scripts, test binaries), exactly
//! as editing project files through `edit_file` already may.
use crate::protocol::RunCommand;
use std::path::{Component, Path, PathBuf};

/// Why a command landed in its tier; `Ask` carries the reason shown to the user.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Tier {
    /// Read-only or routine in-project work: run without review or prompt.
    Safe,
    /// Destructive or risky: always prompt, with this reason.
    Ask(&'static str),
    /// Ambiguous: learned approval, then model review, then prompt.
    Review,
}

const DELETE: &str = "Deletes files or folders";
const WRITE: &str = "Writes or overwrites files";
const NETWORK: &str = "Network download or remote execution";
const EXEC: &str = "Runs dynamically supplied or downloaded code";
const SYSTEM: &str = "Changes system state or privileges";
const GIT: &str = "Destructive git operation";
const OPAQUE: &str = "Opaque encoded command";

/// Removes directories or their contents, possibly recursively.
const DELETE_COMMANDS: &[&str] =
    &["remove-item", "ri", "rm", "rmdir", "rd", "del", "erase", "shred", "truncate"];
/// Creates or overwrites file contents.
const WRITE_COMMANDS: &[&str] = &[
    "set-content",
    "sc",
    "out-file",
    "add-content",
    "ac",
    "clear-content",
    "copy-item",
    "cp",
    "copy",
    "move-item",
    "mv",
    "move",
    "install",
    "tee",
    "tee-object",
    "set-item",
    "si",
    "dd",
    "diskpart",
    "fdisk",
    "wipefs",
    "blkdiscard",
];
/// Talks to the network to fetch or send data, or runs code on another machine.
const NETWORK_COMMANDS: &[&str] = &[
    "curl",
    "wget",
    "invoke-webrequest",
    "iwr",
    "invoke-restmethod",
    "irm",
    "aria2c",
    "nc",
    "ncat",
    "netcat",
    "socat",
    "telnet",
    "ssh",
    "scp",
    "sftp",
    "ftp",
    "bitsadmin",
    "certutil",
];
/// Runs code supplied in the command itself rather than naming a project file.
const EXEC_COMMANDS: &[&str] = &["invoke-expression", "iex", "invoke-command", "icm", "eval"];
/// Changes OS-level state: privileges, services, processes, registry, power.
const SYSTEM_COMMANDS: &[&str] = &[
    "sudo",
    "su",
    "doas",
    "runas",
    "kill",
    "killall",
    "pkill",
    "taskkill",
    "stop-process",
    "spps",
    "shutdown",
    "reboot",
    "halt",
    "poweroff",
    "restart-computer",
    "stop-computer",
    "reg",
    "regedit",
    "schtasks",
    "bcdedit",
    "wbadmin",
    "vssadmin",
    "dism",
    "cipher",
    "takeown",
    "icacls",
    "cacls",
    "chmod",
    "chown",
    "chgrp",
    "attrib",
    "start-process",
    "saps",
    "net",
];

/// Distinctive cmdlet names that are dangerous anywhere in a segment (inside a
/// script block, after a call operator, …), not just in command position. Short
/// names such as `rm` are only matched in command position, so searching for the
/// text `rm` stays quiet.
const DISTINCTIVE: &[&str] =
    &["remove-item", "clear-content", "set-content", "out-file", "add-content", "copy-item", "move-item"];

/// Destructive substrings searched for in interpreter payloads (`python -c`, …)
/// and shell scripts, where command-position matching cannot see inside.
const RAW_DESTRUCTIVE: &[&str] = &[
    "rmtree(",
    "os.remove(",
    "os.unlink(",
    ".unlink(",
    "downloadstring",
    "downloadfile",
    "frombase64string",
];

/// Commands that only read or print their arguments, so a destructive-looking
/// token in their arguments is data (a search pattern, a line echo prints), not
/// code. The anywhere-in-segment scans skip these.
const INERT: &[&str] = &[
    "rg",
    "grep",
    "egrep",
    "fgrep",
    "findstr",
    "select-string",
    "sls",
    "cat",
    "get-content",
    "type",
    "echo",
    "printf",
    "write-output",
    "write-host",
    "head",
    "tail",
    "wc",
    "ls",
    "dir",
    "get-childitem",
    "gci",
];

pub(super) fn classify(root: &Path, command: &RunCommand) -> Tier {
    let program = base_name(&command.program);
    if matches!(program.as_str(), "powershell" | "pwsh")
        && command.args.iter().any(|arg| {
            let lower = arg.to_ascii_lowercase();
            lower == "-encodedcommand"
                || lower.starts_with("-encodedcommand=")
                || lower == "-enc"
                || lower == "-e"
        })
    {
        return Tier::Ask(OPAQUE);
    }
    let effective = effective(command, &program);
    if let Some(reason) = destructive_reason(&effective) {
        return Tier::Ask(reason);
    }
    if effective.outer_ok
        && !effective.opaque
        && !effective.segments.is_empty()
        && effective.segments.iter().all(|segment| segment_safe(segment))
        && effective.segments.iter().all(|segment| !path_escapes(root, segment))
    {
        Tier::Safe
    } else {
        Tier::Review
    }
}

/// The command as the classifier sees it: shell wrappers are unwrapped to the
/// segments of their script, everything else is one segment of literal tokens.
struct Effective {
    segments: Vec<Vec<String>>,
    /// Script text (shell body or interpreter payload) to scan for raw patterns.
    scripts: Vec<String>,
    /// Variable expansion or substitution makes a script's effects unknowable
    /// from its text, so it can never be `Safe`.
    opaque: bool,
    /// The wrapper (if any) was invoked with benign flags only, and a direct
    /// program is a bare name rather than a path to some binary.
    outer_ok: bool,
}

fn effective(command: &RunCommand, program: &str) -> Effective {
    let direct = |opaque: bool, scripts: Vec<String>| Effective {
        segments: vec![direct_segment(command)],
        scripts,
        opaque,
        outer_ok: bare(&command.program),
    };
    match program {
        "powershell" | "pwsh" => match powershell_script(&command.args) {
            Some((script, outer_ok)) => shell(&script, outer_ok),
            None => direct(false, vec![]),
        },
        "sh" | "bash" | "zsh" | "dash" | "ash" | "ksh" => match posix_script(&command.args) {
            Some((script, outer_ok)) => shell(&script, outer_ok),
            None => direct(false, vec![]),
        },
        "cmd" => {
            let first = command
                .args
                .first()
                .map_or_else(String::new, |arg| arg.to_ascii_lowercase());
            // %-expansion (%PATH%, %VAR%) is cmd's variable substitution.
            if matches!(first.as_str(), "/c" | "/k") && command.args.len() > 1 {
                shell(&command.args[1..].join(" "), true)
            } else {
                direct(false, vec![])
            }
        }
        _ => {
            let script = interpreter_script(program, &command.args);
            let opaque = script.is_some();
            direct(opaque, script.into_iter().collect())
        }
    }
}

fn shell(script: &str, outer_ok: bool) -> Effective {
    Effective {
        segments: tokenize(script),
        scripts: vec![script.to_string()],
        opaque: script.contains('$')
            || script.contains('`')
            || script.contains('%')
            || script.contains("@(")
            || script.contains("<(")
            || script.contains(">("),
        outer_ok,
    }
}

fn direct_segment(command: &RunCommand) -> Vec<String> {
    let mut segment = vec![command.program.clone()];
    segment.extend(command.args.iter().cloned());
    segment
}

/// A bare program name (no `/` or `\`): a path names a specific binary whose
/// effects cannot be established from its name, so it is never `Safe`.
fn bare(program: &str) -> bool {
    !program.contains('/') && !program.contains('\\')
}

/// Lowercases a token and drops surrounding quotes.
fn low(token: &str) -> String {
    token.trim_matches(|c| c == '"' || c == '\'').to_ascii_lowercase()
}

/// The file-name portion of a token, lowercased, with one known executable
/// suffix removed: `C:\tools\Git.EXE` and `git` both classify as `git`.
fn base_name(token: &str) -> String {
    let token = token.trim_matches(|c| c == '"' || c == '\'');
    let file = token.rsplit(['/', '\\']).next().unwrap_or(token);
    let lower = file.to_ascii_lowercase();
    for suffix in [".exe", ".com", ".bat", ".cmd", ".ps1", ".scr"] {
        if let Some(stripped) = lower.strip_suffix(suffix) {
            return stripped.to_string();
        }
    }
    lower
}
/// The `-Command` script of a PowerShell invocation, if it has one inline.
/// `outer_ok` is false when flags other than the benign startup switches are
/// present (an execution-policy override, a window style, …).
fn powershell_script(args: &[String]) -> Option<(String, bool)> {
    let mut outer_ok = true;
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        let lower = arg.to_ascii_lowercase();
        if lower == "-command" || lower == "-c" {
            let script = args[index + 1..].join(" ");
            return (!script.trim().is_empty()).then_some((script, outer_ok));
        }
        if lower.starts_with("-command=") {
            let script = &arg[arg.find('=').unwrap() + 1..];
            return (!script.is_empty()).then_some((script.to_string(), outer_ok));
        }
        if !lower.starts_with('-') {
            // `powershell -NoProfile "Get-Date"`: the first bare argument is the command.
            return Some((args[index..].join(" "), outer_ok));
        }
        match lower.as_str() {
            "-noprofile" | "-noninteractive" | "-nologo" => index += 1,
            // Flags that take a value: not benign, and the value is not the script.
            "-executionpolicy" | "-windowstyle" | "-workingdirectory" | "-inputformat" | "-outputformat"
            | "-configurationname" => {
                outer_ok = false;
                index += 2;
            }
            "-file" => return None,
            _ => {
                outer_ok = false;
                index += 1;
            }
        }
    }
    None
}

/// The `-c` script of a POSIX shell invocation, if any. Only `-l` (login) may
/// accompany it before the command can be `Safe`.
fn posix_script(args: &[String]) -> Option<(String, bool)> {
    let mut outer_ok = true;
    for (index, arg) in args.iter().enumerate() {
        let lower = arg.to_ascii_lowercase();
        if lower == "-c" {
            return args.get(index + 1).map(|script| (script.clone(), outer_ok));
        }
        if lower.len() > 1 && lower.starts_with('-') && lower[1..].chars().all(|c| c.is_ascii_alphabetic()) {
            let flags = &lower[1..];
            if flags.contains('c') {
                outer_ok &= flags.chars().all(|c| c == 'l' || c == 'c');
                return args.get(index + 1).map(|script| (script.clone(), outer_ok));
            }
            outer_ok &= flags.chars().all(|c| c == 'l');
            continue;
        }
        // A bare operand is a script file; its contents are not visible here.
        return None;
    }
    None
}

/// The inline payload of an interpreter `-c`/`-e`/`-r` invocation.
fn interpreter_script(program: &str, args: &[String]) -> Option<String> {
    let flags: &[&str] = match program {
        "python" | "python3" | "py" => &["-c"],
        "node" => &["-e", "--eval"],
        "ruby" | "perl" => &["-e"],
        "php" => &["-r"],
        _ => return None,
    };
    let mut index = 0;
    while index + 1 < args.len() {
        if flags.contains(&args[index].to_ascii_lowercase().as_str()) {
            return Some(args[index + 1].clone());
        }
        index += 1;
    }
    None
}
/// Splits a shell script into command segments on `;`, newlines, `|`, `&&`, and
/// `||` outside quotes. Redirects become `>`/`>>` tokens; `2>&1`-style fd
/// duplications become `>&1` tokens. Quotes are stripped. Deliberately
/// approximate — it only has to see command positions and redirects, and any
/// doubt falls through to `Review`, never to `Safe`.
fn tokenize(script: &str) -> Vec<Vec<String>> {
    let mut segments: Vec<Vec<String>> = Vec::new();
    let mut segment: Vec<String> = Vec::new();
    let mut token = String::new();
    let mut quote: Option<char> = None;
    let mut chars = script.chars().peekable();
    macro_rules! flush_token {
        () => {
            if !token.is_empty() {
                segment.push(std::mem::take(&mut token));
            }
        };
    }
    macro_rules! flush_segment {
        () => {{
            flush_token!();
            if !segment.is_empty() {
                segments.push(std::mem::take(&mut segment));
            }
        }};
    }
    while let Some(c) = chars.next() {
        if let Some(open) = quote {
            if c == open {
                quote = None;
            } else if c == '\\'
                && open == '"'
                && chars.peek().is_some_and(|next| matches!(next, '$' | '`' | '"' | '\\'))
            {
                token.push(chars.next().unwrap());
            } else {
                token.push(c);
            }
            continue;
        }
        match c {
            '\'' | '"' => quote = Some(c),
            '\\' => match chars.peek() {
                // An escape only before whitespace, an operator, a quote, or
                // itself; before anything else the backslash is literal text
                // (a Windows path such as `C:\src\main.rs`).
                Some(next)
                    if matches!(next, ' ' | '\t' | ';' | '|' | '&' | '<' | '>' | '\'' | '"' | '\\') =>
                {
                    token.push(chars.next().unwrap());
                }
                _ => token.push('\\'),
            },
            '#' if token.is_empty() => {
                for next in chars.by_ref() {
                    if next == '\n' {
                        break;
                    }
                }
            }
            c if c.is_whitespace() => flush_token!(),
            ';' | '\n' => flush_segment!(),
            '|' => {
                if chars.peek() == Some(&'|') {
                    chars.next();
                }
                flush_segment!();
            }
            '&' => {
                if chars.peek() == Some(&'&') {
                    chars.next();
                    flush_segment!();
                } else if chars.peek() == Some(&'>') {
                    chars.next();
                    flush_token!();
                    if chars.peek() == Some(&'>') {
                        chars.next();
                        segment.push(">>".into());
                    } else {
                        segment.push(">".into());
                    }
                } else {
                    // A call operator (`& { … }`) or background marker.
                    flush_token!();
                    segment.push("&".into());
                }
            }
            '<' => {
                flush_token!();
                segment.push("<".into());
                if chars.peek() == Some(&'<') {
                    chars.next();
                    segment.push("<".into());
                }
            }
            '>' => {
                flush_token!();
                if chars.peek() == Some(&'&') {
                    chars.next();
                    let mut target = String::new();
                    while chars
                        .peek()
                        .is_some_and(|next| next.is_ascii_alphanumeric() || *next == '_' || *next == '-')
                    {
                        target.push(chars.next().unwrap());
                    }
                    segment.push(format!(">&{target}"));
                } else if chars.peek() == Some(&'>') {
                    chars.next();
                    segment.push(">>".into());
                } else {
                    segment.push(">".into());
                }
            }
            '(' | ')' | '{' | '}' => {
                flush_token!();
                segment.push(c.to_string());
            }
            _ => token.push(c),
        }
    }
    flush_segment!();
    segments
}
fn destructive_reason(effective: &Effective) -> Option<&'static str> {
    // Subexpressions and process substitutions execute whatever is inside the
    // parentheses, even when the outer command merely reads or prints.
    let subexpr = effective
        .scripts
        .iter()
        .any(|script| ["$(", "@(", "<(", ">("].iter().any(|marker| script.contains(marker)));
    for segment in &effective.segments {
        if segment.is_empty() {
            continue;
        }
        // A redirect to a file truncates or appends to it; `NUL`, `null`, and
        // `/dev/null` targets and fd duplications (`2>&1`) write nowhere.
        for (index, token) in segment.iter().enumerate() {
            if token == ">" || token == ">>" {
                let target = segment.get(index + 1).map(|token| low(token));
                if !matches!(target.as_deref(), None | Some("nul" | "null" | "/dev/null" | "$null")) {
                    return Some(WRITE);
                }
            }
        }
        let word = base_name(&segment[0]);
        let tokens: Vec<String> = segment.iter().map(|token| low(token)).collect();
        if let Some(reason) = command_reason(&word, &tokens) {
            return Some(reason);
        }
        if word == "xargs" {
            for token in &tokens[1..] {
                if let Some(reason) = command_reason(&base_name(token), &tokens) {
                    return Some(reason);
                }
            }
        }
        if subexpr || !INERT.contains(&word.as_str()) {
            for token in &tokens[1..] {
                let name = base_name(token);
                if subexpr || DISTINCTIVE.contains(&name.as_str()) {
                    if let Some(reason) = command_reason(&name, &tokens) {
                        return Some(reason);
                    }
                    if DISTINCTIVE.contains(&name.as_str()) {
                        return Some(WRITE);
                    }
                }
            }
        }
    }
    let all_inert = effective
        .segments
        .iter()
        .all(|segment| segment.first().is_some_and(|token| INERT.contains(&base_name(token).as_str())));
    if !effective.scripts.is_empty() && (subexpr || !all_inert) {
        for script in &effective.scripts {
            let lower = script.to_ascii_lowercase();
            if RAW_DESTRUCTIVE.iter().any(|pattern| lower.contains(pattern)) {
                return Some(DELETE);
            }
        }
    }
    None
}

/// Why a command in command position is destructive, if it is. `tokens` are the
/// segment's lowercased tokens, for flag-based checks.
fn command_reason(word: &str, tokens: &[String]) -> Option<&'static str> {
    match word {
        _ if DELETE_COMMANDS.contains(&word) => Some(DELETE),
        _ if WRITE_COMMANDS.contains(&word) || word == "format" || word.starts_with("mkfs") => Some(WRITE),
        _ if NETWORK_COMMANDS.contains(&word) => Some(NETWORK),
        _ if EXEC_COMMANDS.contains(&word) => Some(EXEC),
        _ if SYSTEM_COMMANDS.contains(&word) => Some(SYSTEM),
        "git" => git_reason(tokens),
        "cargo" => {
            let value_flags = CARGO_VALUE_FLAGS;
            if subcommand(tokens, value_flags).as_deref() == Some("clean") {
                Some(DELETE)
            } else if tokens.iter().any(|token| token.starts_with("--fix")) {
                Some(WRITE)
            } else {
                None
            }
        }
        "sed" => tokens.iter().any(|token| short_flags(token).contains('i')).then_some(WRITE),
        "perl" => tokens.iter().any(|token| token.starts_with("-i")).then_some(WRITE),
        "ln" => {
            tokens.iter().any(|token| short_flags(token).contains('f') || token == "--force").then_some(WRITE)
        }
        "sort" => tokens.iter().any(|token| token == "-o" || token.starts_with("--output")).then_some(WRITE),
        "find" => tokens
            .iter()
            .any(|token| {
                matches!(
                    token.as_str(),
                    "-delete" | "-exec" | "-execdir" | "-ok" | "-okdir" | "-fprint" | "-fprintf" | "-fls"
                )
            })
            .then_some(DELETE),
        "chkdsk" => tokens.iter().any(|token| matches!(token.as_str(), "/f" | "/r" | "/x")).then_some(SYSTEM),
        _ => None,
    }
}

/// Cargo flags that take a separate value, for finding its subcommand.
const CARGO_VALUE_FLAGS: &[&str] = &[
    "-p",
    "--package",
    "--features",
    "--target",
    "--manifest-path",
    "--target-dir",
    "--jobs",
    "-j",
    "--config",
    "--color",
    "--message-format",
];

/// The letters of a short-flag token (`-rf` → `rf`), or empty for anything else.
fn short_flags(token: &str) -> &str {
    match token.strip_prefix('-') {
        Some(flags)
            if !flags.is_empty()
                && !flags.starts_with('-')
                && flags.chars().all(|c| c.is_ascii_alphabetic()) =>
        {
            flags
        }
        _ => "",
    }
}

/// Finds a subcommand that takes a separate value (`--features regex`),
/// returning the first token that is neither a flag nor such a value.
fn subcommand(tokens: &[String], value_flags: &[&str]) -> Option<String> {
    let mut skip_next = false;
    for token in tokens.iter().skip(1) {
        if skip_next {
            skip_next = false;
            continue;
        }
        if token.starts_with('-') {
            skip_next = value_flags.contains(&token.as_str());
            continue;
        }
        return Some(token.clone());
    }
    None
}
/// The subcommand of a git segment and its token index, skipping global
/// options and their separate values (`git -C ../repo status`).
fn git_subcommand(tokens: &[String]) -> Option<(String, usize)> {
    let mut index = 1;
    while index < tokens.len() {
        let token = &tokens[index];
        if matches!(
            token.as_str(),
            "-c" | "-C" | "--git-dir" | "--work-tree" | "--namespace" | "--super-prefix" | "--config-env"
        ) {
            index += 2;
            continue;
        }
        if token.starts_with('-') {
            index += 1;
            continue;
        }
        return Some((token.clone(), index));
    }
    None
}

fn git_reason(tokens: &[String]) -> Option<&'static str> {
    let (subcommand, index) = git_subcommand(tokens)?;
    let rest = &tokens[index + 1..];
    let has = |list: &[&str]| rest.iter().any(|token| list.contains(&token.as_str()));
    let destructive = match subcommand.as_str() {
        "reset" | "clean" | "restore" | "rm" | "mv" | "update-ref" | "prune" => true,
        "checkout" | "switch" => has(&["-f", "--force"]) || rest.iter().any(|token| token == "--"),
        "push" => rest.iter().any(|token| {
            token.starts_with("--force")
                || token.starts_with('+')
                || matches!(token.as_str(), "--mirror" | "--delete")
        }),
        "branch" | "tag" => rest.iter().any(|token| matches!(token.as_str(), "-d" | "-D" | "--delete")),
        "remote" => {
            matches!(rest.first().map(String::as_str), Some("add" | "rm" | "remove" | "set-url" | "prune"))
        }
        "config" => !config_readonly(tokens),
        "stash" => matches!(
            rest.first().map(String::as_str),
            None | Some("push" | "pop" | "drop" | "clear" | "apply")
        ),
        "reflog" => has(&["expire", "delete"]),
        _ => false,
    };
    (destructive || tokens.iter().any(|token| token.starts_with("--hard"))).then_some(GIT)
}

fn config_readonly(tokens: &[String]) -> bool {
    if tokens.iter().any(|token| {
        matches!(token.as_str(), "--get" | "--list" | "--get-all" | "--get-regexp" | "--get-urlmatch" | "-l")
    }) {
        return true;
    }
    // `git config <key>` reads; `git config <key> <value>` writes.
    let Some((_, index)) = git_subcommand(tokens) else { return true };
    tokens[index + 1..].iter().filter(|token| !token.starts_with('-')).count() <= 1
}
fn segment_safe(segment: &[String]) -> bool {
    if segment.is_empty() {
        return false;
    }
    if !bare(&segment[0]) {
        return false;
    }
    let word = base_name(&segment[0]);
    let tokens: Vec<String> = segment.iter().map(|token| low(token)).collect();
    // `<program> --version/--help` only prints and exits.
    if tokens.len() == 2
        && matches!(tokens[1].as_str(), "--version" | "-v" | "-V" | "--help" | "-h" | "help" | "version")
    {
        return true;
    }
    match word.as_str() {
        "git" => git_safe(segment, &tokens),
        "cargo" => cargo_safe(segment, &tokens),
        "rustfmt" => {
            tokens.iter().any(|token| token == "--check")
                && !tokens.iter().any(|token| token.starts_with("--emit") || token.starts_with("--config"))
        }
        "rg" => !tokens.iter().any(|token| token.starts_with("--pre") || token == "--hostname-bin"),
        "grep" | "egrep" | "fgrep" | "findstr" | "select-string" | "sls" => true,
        "ls" | "dir" | "gci" | "get-childitem" | "cat" | "type" | "gc" | "get-content" | "head" | "tail"
        | "wc" | "stat" | "file" | "pwd" | "get-location" | "gl" | "get-date" | "date" | "hostname"
        | "whoami" | "uname" | "echo" | "printf" | "write-output" | "write-host" | "which" | "where"
        | "test-path" | "resolve-path" | "get-item" | "get-command" | "fc" | "diff" | "cmp"
        | "compare-object" | "measure-object" | "select-object" | "sort-object" | "tree" | "true"
        | "false" | ":" => true,
        "sort" => !tokens.iter().any(|token| token == "-o" || token.starts_with("--output")),
        "find" => !tokens.iter().any(|token| {
            matches!(
                token.as_str(),
                "-delete" | "-exec" | "-execdir" | "-ok" | "-okdir" | "-fprint" | "-fprintf" | "-fls"
            )
        }),
        "pytest" => pytest_safe(&tokens[1..]),
        "python" | "python3" | "py" => {
            tokens.len() >= 3
                && tokens[1] == "-m"
                && matches!(tokens[2].as_str(), "pytest" | "unittest")
                && pytest_safe(&tokens[3..])
        }
        "go" => {
            tokens.get(1).map(String::as_str) == Some("test")
                && !tokens.iter().any(|token| token.starts_with("--exec") || token == "-exec")
        }
        "command" => tokens.len() >= 3 && matches!(tokens[1].as_str(), "-v" | "-V"),
        _ => false,
    }
}

fn pytest_safe(rest: &[String]) -> bool {
    !rest.iter().any(|token| {
        matches!(token.as_str(), "-o" | "-p" | "-c" | "--override-ini" | "--config-file")
            || token.starts_with("--override-ini=")
            || token.starts_with("--config-file=")
    })
}

fn git_safe(segment: &[String], tokens: &[String]) -> bool {
    let Some((subcommand, index)) = git_subcommand(tokens) else { return false };
    // Global options that run another command or redirect output. Checked on
    // the original tokens: lowercasing would conflate `git -C <path>` with
    // `git -c <config>` and `-P` (--no-pager) with `-p` (--paginate).
    if segment[..index].iter().any(|token| matches!(token.as_str(), "-c" | "-p"))
        || tokens[..index].iter().any(|token| {
            matches!(token.as_str(), "--paginate" | "--config-env")
                || token.starts_with("--config-env=")
        })
    {
        return false;
    }
    if tokens.iter().any(|token| {
        token.starts_with("--output")
            || token.starts_with("--ext-diff")
            || token.starts_with("--textconv")
            || token.starts_with("--open-files-in-pager")
            || token.starts_with("--exec")
            || token.starts_with("--upload-pack")
            || token.starts_with("--receive-pack")
            || token.starts_with("--recurse-submodules")
            || token == "--shell"
    }) {
        return false;
    }
    let rest = &tokens[index + 1..];
    match subcommand.as_str() {
        "status" | "diff" | "log" | "show" | "blame" | "annotate" | "ls-files" | "ls-tree" | "rev-parse"
        | "rev-list" | "describe" | "grep" | "shortlog" | "whatchanged" | "cat-file" | "name-rev"
        | "count-objects" | "diff-tree" | "var" => true,
        // Listing flags only; naming a branch creates it.
        "branch" => rest.iter().all(|token| {
            matches!(
                token.as_str(),
                "-a" | "-r" | "-v" | "-vv" | "--list" | "-l" | "--show-current" | "--all" | "--remotes"
            )
        }),
        "tag" => {
            rest.iter().all(|token| token.starts_with('-'))
                && !rest.iter().any(|token| {
                    matches!(
                        token.as_str(),
                        "-d" | "-D" | "-a" | "-f" | "-s" | "-u" | "-m" | "-F" | "--delete" | "--force"
                    )
                })
        }
        "remote" => {
            rest.is_empty()
                || rest.iter().map(String::as_str).collect::<Vec<_>>() == ["-v"]
                || rest.first().map(String::as_str) == Some("get-url")
        }
        "config" => config_readonly(tokens),
        "stash" => matches!(rest.first().map(String::as_str), Some("list" | "show")),
        "worktree" => rest.first().map(String::as_str) == Some("list"),
        _ => false,
    }
}

fn cargo_safe(segment: &[String], tokens: &[String]) -> bool {
    let Some(subcommand) = subcommand(tokens, CARGO_VALUE_FLAGS) else { return false };
    if subcommand == "fmt" {
        return tokens.iter().any(|token| token == "--check");
    }
    if !matches!(subcommand.as_str(), "test" | "check" | "build" | "clippy") {
        return false;
    }
    // `-Z` is checked on the original tokens: lowercasing would lose the case.
    !tokens.iter().any(|token| {
        token.starts_with("--fix")
            || token == "--config"
            || token.starts_with("--config=")
            || token.starts_with("--out-dir")
    }) && !segment.iter().any(|token| short_flags(token).starts_with('Z'))
}
/// Whether any argument names a path outside `root`: an absolute path elsewhere,
/// a `..` that climbs out, `~`, or a home/environment reference. Only ever
/// downgrades `Safe` to `Review`.
fn path_escapes(root: &Path, segment: &[String]) -> bool {
    segment.iter().skip(1).any(|token| {
        let token = token.trim_matches(|c| c == '"' || c == '\'');
        let lower = token.to_ascii_lowercase();
        if lower.contains("$home")
            || lower.contains("${home}")
            || lower.contains("$env:")
            || lower.contains("${env:")
            || lower.contains("%userprofile%")
            || lower.contains("%home%")
        {
            return true;
        }
        if token == "~" || token.starts_with("~/") || token.starts_with("~\\") {
            return true;
        }
        // For a flag, the path (if any) is the value after `=`.
        let candidate = if token.starts_with('-') {
            token.split_once('=').map_or(token, |(_, value)| value)
        } else {
            token
        };
        if candidate.is_empty() {
            return false;
        }
        let path = Path::new(candidate);
        if path.is_absolute() {
            return !normalize(path).starts_with(root);
        }
        if candidate.split(['/', '\\']).any(|part| part == "..") {
            return !normalize(&root.join(candidate)).starts_with(root);
        }
        false
    })
}

/// Lexically resolves `.` and `..` components without touching the filesystem.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}
