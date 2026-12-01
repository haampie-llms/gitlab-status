//! Cuts the part of a job log that says why the job failed.
//!
//! The end of a log is rarely it: after the script GitLab runs `after_script`,
//! uploads artifacts and cleans up, which can be tens of kilobytes. The runner
//! marks those sections in the log, so the excerpt is the end of the
//! `step_script` section if the marker is there, and the end of the log
//! otherwise (the job died before or without a script, or the log was cut off
//! at GitLab's size limit).

/// Longer lines (compiler and linker command lines, mostly) are cut to this
/// many characters, from the middle: what a line is about is at its start, and
/// what went wrong at its end.
const LINE_MAX: usize = 400;
const LINE_HEAD: usize = 150;

/// Spack pads install paths in CI with repetitions of this directory name,
/// which makes every path in a build log some 250 characters longer.
const PADDING: &str = "__spack_path_placeholder__";

/// Spack's CI ends every failed build job with the same instructions for
/// reproducing it; they say nothing about this failure.
const BOILERPLATE: (&str, &str) = ("To reproduce this build locally, run:", "... then follow the printed instructions.");
/// And a warning per log file it could not save, for the same reason.
const BOILERPLATE_LINE: &str = "==> Warning: Unable to copy files";

#[derive(Debug, PartialEq, Clone, Copy)]
pub enum Kind {
    /// The end of the job's script.
    Script,
    /// The end of the log.
    Tail,
}

/// `raw` is the end of a job log; `partial` says that it does not start at
/// the beginning of the log, so its first line may be incomplete. Returns
/// whole lines from the end, about `limit` bytes of them.
pub fn extract(raw: &[u8], partial: bool, limit: usize) -> (Kind, String) {
    let text = String::from_utf8_lossy(raw);
    let mut text: &str = &text;
    if partial {
        text = text.split_once('\n').map_or("", |(_, rest)| rest);
    }
    let (kind, text) = match script_end(text) {
        // The marker has a line of its own; the timestamp before it goes too.
        Some(at) => (Kind::Script, &text[..text[..at].rfind('\n').map_or(0, |i| i + 1)]),
        None => (Kind::Tail, text),
    };
    let mut all: Vec<String> = text.split('\n').map(clean).collect();
    drop_boilerplate(&mut all);
    let mut lines: Vec<String> = Vec::new();
    let mut size = 0;
    for line in all.into_iter().rev() {
        // No blank lines at the end, and never two in a row.
        if line.is_empty() && lines.last().map_or(true, |l| l.is_empty()) {
            continue;
        }
        if size + line.len() + 1 > limit && !lines.is_empty() {
            break;
        }
        size += line.len() + 1;
        lines.push(line);
    }
    while lines.last().map_or(false, |l| l.is_empty()) {
        lines.pop();
    }
    lines.reverse();
    let mut out = lines.join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    (kind, out)
}

/// Position of the last `section_end:<time>:step_script` marker.
fn script_end(text: &str) -> Option<usize> {
    text.rmatch_indices("section_end:").map(|(at, _)| at).find(|&at| {
        let rest = text[at + "section_end:".len()..].trim_start_matches(|c: char| c.is_ascii_digit());
        rest.strip_prefix(":step_script").map_or(false, |r| !r.starts_with(is_name))
    })
}

fn is_name(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// One log line as a terminal would end up showing it, without colors.
fn clean(line: &str) -> String {
    let line = strip_stamp(line).trim_end_matches('\r');
    // A carriage return starts the line over (progress output).
    let line = line.rsplit('\r').next().unwrap_or("");
    let mut out = String::with_capacity(line.len().min(LINE_MAX + 8));
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            // ANSI escape sequence: ESC [ parameters final-byte.
            '\x1b' => {
                if chars.next_if_eq(&'[').is_some() {
                    while let Some(c) = chars.next() {
                        if ('\x40'..='\x7e').contains(&c) {
                            break;
                        }
                    }
                }
            }
            '\t' => out.push(c),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    let out = collapse_padding(&strip_markers(&out));
    let out = out.trim_end();
    let length = out.chars().count();
    if length <= LINE_MAX {
        return out.to_string();
    }
    let at = |n: usize| out.char_indices().nth(n).map_or(out.len(), |(i, _)| i);
    format!("{} […] {}", &out[..at(LINE_HEAD)], &out[at(length - (LINE_MAX - LINE_HEAD))..])
}

/// `/spack/__spack_path_placeholder__/__spack_path_placeh/linux/zlib` ->
/// `/spack/[padding]/linux/zlib`. The last repetition is usually cut short.
fn collapse_padding(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(at) = rest.find(PADDING) {
        out.push_str(&rest[..at]);
        out.push_str("[padding]");
        rest = &rest[at + PADDING.len()..];
        while let Some(next) = rest.strip_prefix('/') {
            let part = &next[..next.find(|c| !is_name(c)).unwrap_or(next.len())];
            if part.is_empty() || !PADDING.starts_with(part) {
                break;
            }
            rest = &next[part.len()..];
        }
    }
    out.push_str(rest);
    out
}

fn drop_boilerplate(lines: &mut Vec<String>) {
    lines.retain(|l| !l.starts_with(BOILERPLATE_LINE));
    while let Some(from) = lines.iter().position(|l| l == BOILERPLATE.0) {
        // Only as a block: if its end is not near, leave the rest alone.
        let Some(len) = lines[from..].iter().take(15).position(|l| l == BOILERPLATE.1) else {
            break;
        };
        lines.drain(from..=from + len);
    }
}

/// Runners can prefix every line with `2026-12-01T05:15:27.063345Z 01E `:
/// a timestamp, the stream, and `+` instead of the space when the line
/// continues the previous one.
fn strip_stamp(line: &str) -> &str {
    let b = line.as_bytes();
    let stamped = b.len() >= 24
        && b[4] == b'-'
        && b[7] == b'-'
        && b[10] == b'T'
        && b[..4].iter().all(u8::is_ascii_digit);
    if !stamped {
        return line;
    }
    let Some(z) = b[..b.len().min(40)].iter().position(|&c| c == b'Z') else {
        return line;
    };
    let rest = &b[z + 1..];
    let flagged = rest.len() >= 4
        && rest[0] == b' '
        && rest[1].is_ascii_hexdigit()
        && rest[2].is_ascii_hexdigit()
        && matches!(rest[3], b'O' | b'E');
    if !flagged {
        return line;
    }
    let skip = z + 5 + matches!(rest.get(4), Some(b' ' | b'+')) as usize;
    &line[skip..]
}

/// Removes `section_start:<time>:<name>[options]` and `section_end:<time>:<name>`.
fn strip_markers(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    loop {
        let at = match (rest.find("section_start:"), rest.find("section_end:")) {
            (Some(a), Some(b)) => a.min(b),
            (Some(a), None) | (None, Some(a)) => a,
            (None, None) => break,
        };
        let after = &rest[at..];
        let after = &after[after.find(':').map_or(0, |i| i + 1)..];
        let digits = after.trim_start_matches(|c: char| c.is_ascii_digit());
        let Some(name) = digits.strip_prefix(':').filter(|_| digits.len() < after.len()) else {
            // Not a marker after all: keep the text and look further.
            out.push_str(&rest[..rest.len() - after.len()]);
            rest = after;
            continue;
        };
        let mut tail = name.trim_start_matches(is_name);
        if tail.starts_with('[') {
            tail = tail.find(']').map_or(tail, |i| &tail[i + 1..]);
        }
        out.push_str(&rest[..at]);
        rest = tail;
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOG: &str = "2026-12-01T05:13:01.000001Z 00O section_start:1796100000:step_script\r\x1b[0K\x1b[36;1mExecuting \"step_script\" stage of the job script\x1b[0;m\n\
        2026-12-01T05:13:02.000001Z 01O \x1b[32;1m$ spack install\x1b[0;m\n\
        2026-12-01T05:13:03.000001Z 01O   0%\r 50%\r100% fetched\r\n\
        2026-12-01T05:15:27.063352Z 01E   NameError: name 'os' is not defined\n\
        2026-12-01T05:15:27.063353Z 01E \x1b[1;31m==> Error:\x1b[0m The following packages failed to install:\n\
        2026-12-01T05:15:27.881325Z 01O \n\
        2026-12-01T05:15:27.881326Z 01O \n\
        2026-12-01T05:15:29.763109Z 00O section_end:1796100329:step_script\r\x1b[0K\n\
        2026-12-01T05:15:29.763200Z 00O section_start:1796100329:after_script[collapsed=true]\r\x1b[0K\x1b[36;1mRunning after_script\x1b[0;m\n\
        2026-12-01T05:15:31.663108Z 01E+Resolving deltas:  90% (1242/1380)\n\
        2026-12-01T05:15:39.082151Z 00O section_end:1796100339:after_script\r\x1b[0K\n\
        2026-12-01T05:15:39.626114Z 00O \x1b[31;1mERROR: Job failed: exit code 1\x1b[0;m\n";

    #[test]
    fn end_of_the_script() {
        let (kind, text) = extract(LOG.as_bytes(), false, 4096);
        assert_eq!(kind, Kind::Script);
        assert_eq!(
            text,
            "Executing \"step_script\" stage of the job script\n\
             $ spack install\n\
             100% fetched\n\
             \x20 NameError: name 'os' is not defined\n\
             ==> Error: The following packages failed to install:\n"
        );
        // A small budget keeps whole lines from the end; a window that starts
        // mid-line loses that line.
        let (_, text) = extract(LOG.as_bytes(), false, 100);
        assert_eq!(text, "  NameError: name 'os' is not defined\n==> Error: The following packages failed to install:\n");
        let from = LOG.find("spack install").unwrap();
        let (kind, text) = extract(LOG[from..].as_bytes(), true, 4096);
        assert_eq!(kind, Kind::Script);
        assert!(text.starts_with("100% fetched\n"), "{text}");
    }

    #[test]
    fn end_of_the_log() {
        // No script section: the runner's last words are all there is.
        let log = "Running with gitlab-runner 19.5.3\r\n\x1b[0Ksection_start:1:prepare_executor\r\x1b[0KPreparing\n\
                   section_end:2:prepare_executor\r\x1b[0K\n\n\n\x1b[31;1mERROR: Job failed: execution took longer than 1h\x1b[0;m\n\n";
        let (kind, text) = extract(log.as_bytes(), false, 4096);
        assert_eq!(kind, Kind::Tail);
        assert_eq!(text, "Running with gitlab-runner 19.5.3\nPreparing\n\nERROR: Job failed: execution took longer than 1h\n");
        assert_eq!(extract(b"", false, 4096), (Kind::Tail, String::new()));
        // Other sections that merely start with the name do not count.
        assert_eq!(extract(b"a\nsection_end:5:step_script_2\nb\n", false, 4096).0, Kind::Tail);
    }

    #[test]
    fn lines() {
        assert_eq!(clean("plain"), "plain");
        assert_eq!(clean("2026-12-01T05:15:31.663108Z 01E+Resolving"), "Resolving");
        assert_eq!(clean("2026-12-01T05:15:31.663108Z 01O   indented"), "  indented");
        assert_eq!(clean("2026-12-01T05:15:31.663108Z 00O"), "");
        assert_eq!(clean("2026-12-01 is a date, section_end: none"), "2026-12-01 is a date, section_end: none");
        assert_eq!(clean("a section_start:12:get_sources[collapsed=true] b section_end:13:get_sources"), "a  b");
        let long = format!("{}{}{}", "é".repeat(200), "x".repeat(100), "ü".repeat(250));
        assert_eq!(clean(&long), format!("{} […] {}", "é".repeat(LINE_HEAD), "ü".repeat(LINE_MAX - LINE_HEAD)));
    }

    #[test]
    fn spack_noise() {
        // Padded paths would otherwise push the error off the end of the line.
        let pad = format!("/home/software/spack{}/__spack_path_placeh/linux-x86_64_v3", "/__spack_path_placeholder__".repeat(8));
        let line = format!("ld: {pad}/libx11-1.8.13/lib/libX11.so: undefined reference to `_XlcGenericLoader'");
        assert_eq!(
            clean(&line),
            "ld: /home/software/spack/[padding]/linux-x86_64_v3/libx11-1.8.13/lib/libX11.so: \
             undefined reference to `_XlcGenericLoader'"
        );
        assert_eq!(clean("a/__spack_path_placeholder__/b __spack_path_placeholder__"), "a/[padding]/b [padding]");
        assert_eq!(clean("x/__spack_path_placeholder__/__spack_path"), "x/[padding]");

        let log = "make: *** [Makefile:5: all] Error 2\n\
                   ==> Error: The following packages failed to install:\n\
                   ==> Warning: Unable to copy files (/tmp/a.gz) to artifacts /b due to exception: gone\n\
                   ==> Warning: Unable to run stand-alone tests due to unsuccessful installation\n\
                   \n\
                   To reproduce this build locally, run:\n\
                   \n\
                   \x20   spack ci reproduce-build https://gitlab.example/api/v4/projects/1/jobs/2/artifacts\n\
                   \n\
                   ... then follow the printed instructions.\n\
                   \n";
        assert_eq!(
            extract(log.as_bytes(), false, 4096).1,
            "make: *** [Makefile:5: all] Error 2\n\
             ==> Error: The following packages failed to install:\n\
             ==> Warning: Unable to run stand-alone tests due to unsuccessful installation\n"
        );
        // A block that does not end is not a block.
        let open = "To reproduce this build locally, run:\nsomething else\n";
        assert_eq!(extract(open.as_bytes(), false, 4096).1, open);
    }
}
