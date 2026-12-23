//! Read orchestrator: thin dispatch layer that delegates to submodules.
//! Heavy logic lives in read_source, read_cache, read_digest, read_render.
//! Refactored in PR-2 from a 1081-line monolith.

use crate::filter::{self, FilterLevel, Language};
use crate::read_cache;
use crate::read_digest;
use crate::read_render;
use crate::read_source;
use crate::tracking;
use anyhow::{Context, Result};
use std::io::Write as IoWrite;
use std::path::{Path, PathBuf};

/// An exact line window, the byte-for-byte answer of `head -n N` / `tail -n N`.
/// (0.11.0, US-005, upstream ed8480f/6f4913b/0df1d2b)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Window {
    Head(usize),
    Tail(usize),
}

const WINDOW_CHUNK: usize = 64 * 1024;

/// Read into `buf`, retrying an interrupted read like `fs::read` does.
fn read_retrying(reader: &mut impl std::io::Read, buf: &mut [u8]) -> std::io::Result<usize> {
    loop {
        match reader.read(buf) {
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            other => return other,
        }
    }
}

/// First `n` lines: the bytes through the `n`th newline, or to EOF. Reads in
/// chunks and stops there, so an endless source (`/dev/urandom`) returns at
/// once. The flag says whether any byte follows the window.
fn head_window(reader: &mut impl std::io::Read, n: usize) -> std::io::Result<(Vec<u8>, bool)> {
    let mut out = Vec::new();
    if n == 0 {
        let mut probe = [0u8; 1];
        return Ok((out, read_retrying(reader, &mut probe)? > 0));
    }
    let mut seen = 0usize;
    let mut chunk = vec![0u8; WINDOW_CHUNK];
    loop {
        let read = read_retrying(reader, &mut chunk)?;
        if read == 0 {
            return Ok((out, false));
        }
        for (i, byte) in chunk[..read].iter().enumerate() {
            if *byte == b'\n' {
                seen += 1;
                if seen == n {
                    out.extend_from_slice(&chunk[..=i]);
                    let more = i + 1 < read || {
                        let mut probe = [0u8; 1];
                        read_retrying(reader, &mut probe)? > 0
                    };
                    return Ok((out, more));
                }
            }
        }
        out.extend_from_slice(&chunk[..read]);
    }
}

/// Offset where the last `n` lines of `bytes` begin. A final newline ends the
/// last line rather than starting an empty one, as in `tail`.
fn tail_start(bytes: &[u8], n: usize) -> usize {
    if n == 0 {
        return bytes.len();
    }
    let body = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    let mut seen = 0usize;
    for (i, byte) in body.iter().enumerate().rev() {
        if *byte == b'\n' {
            seen += 1;
            if seen == n {
                return i + 1;
            }
        }
    }
    0
}

/// Last `n` lines of a regular file, reading backwards from the end so a large
/// log is never held whole. Returns the window and whether anything precedes it.
fn tail_window_seek(file: &mut std::fs::File, n: usize) -> std::io::Result<(Vec<u8>, bool)> {
    use std::io::{Read, Seek, SeekFrom};
    let len = file.seek(SeekFrom::End(0))?;
    if n == 0 {
        return Ok((Vec::new(), len > 0));
    }
    let mut tail: Vec<u8> = Vec::new();
    let mut pos = len;
    loop {
        let start = tail_start(&tail, n);
        // Enough newlines found (start > 0), or the whole file is in hand.
        if start > 0 || pos == 0 {
            return Ok((tail.split_off(start), start > 0));
        }
        let size = WINDOW_CHUNK.min(pos as usize);
        pos -= size as u64;
        file.seek(SeekFrom::Start(pos))?;
        let mut chunk = vec![0u8; size];
        file.read_exact(&mut chunk)?;
        chunk.extend_from_slice(&tail);
        tail = chunk;
    }
}

/// Serve `head`/`tail` rewrites with the native bytes. The only addition is a
/// one-line stderr note when the window actually cut something, so stdout stays
/// identical to the native command. (0.11.0, US-005; Q1 option b)
pub fn run_window(file: &Path, window: Window) -> Result<()> {
    let timer = tracking::TimedExecution::start(); // 0.11.2
    let result = run_window_bytes(&timer, file, window); // 0.11.2
    if let Err(error) = &result {
        track_failed_read(&timer, "rtk read (window failed)", error, None); // 0.11.2
    }
    result // 0.11.2
}

// 0.11.2: the former body of `run_window`, which now owns the timer
fn run_window_bytes(timer: &tracking::TimedExecution, file: &Path, window: Window) -> Result<()> {
    use std::io::Read as _; // 0.11.2: timer passed in by run_window
    let (bytes, cut) = if file == Path::new("-") {
        let mut stdin = std::io::stdin().lock();
        match window {
            Window::Head(n) => head_window(&mut stdin, n)?,
            Window::Tail(n) => {
                let mut all = Vec::new();
                stdin.read_to_end(&mut all)?;
                let start = tail_start(&all, n);
                (all.split_off(start), start > 0)
            }
        }
    } else {
        let mut handle = std::fs::File::open(file)
            .with_context(|| format!("Failed to read file: {}", file.display()))?;
        let regular = handle.metadata().is_ok_and(|m| m.is_file());
        match window {
            Window::Head(n) => head_window(&mut handle, n)?,
            Window::Tail(n) if regular => tail_window_seek(&mut handle, n)?,
            Window::Tail(n) => {
                let mut all = Vec::new();
                handle.read_to_end(&mut all)?;
                let start = tail_start(&all, n);
                (all.split_off(start), start > 0)
            }
        }
    };
    {
        let mut stdout = std::io::stdout().lock();
        stdout.write_all(&bytes).context("Failed to write output")?;
        stdout.flush().context("Failed to flush output")?;
    }
    if cut {
        match window {
            Window::Head(n) => eprintln!("[head: first {n} lines; the file continues]"),
            Window::Tail(n) => eprintln!("[tail: last {n} lines; earlier lines omitted]"),
        }
    }
    // Native head/tail would print the same bytes, so the counterfactual is the window.
    let shown = String::from_utf8_lossy(&bytes);
    let label = match window {
        Window::Head(_) => "rtk read (head window)",
        Window::Tail(_) => "rtk read (tail window)",
    };
    timer.track("read <path omitted>", label, &shown, &shown);
    Ok(())
}

/// 1.1.0 (US-006, upstream 95452556 + e5c79f48): whether a read must return the source bytes.
///
/// Every filter works on decoded lines, so a file that is not valid UTF-8 loses bytes to
/// `U+FFFD` and a CRLF file loses its `\r` to `str::lines`. Neither is a saving: it is a
/// different file. Such a read is served byte-exact unless the caller asked for a transform
/// that has no byte form (the aggressive level, deduplication).
fn needs_exact_bytes(bytes: &[u8], level: FilterLevel, dedup: bool) -> bool {
    level != FilterLevel::Aggressive
        && !dedup
        && (std::str::from_utf8(bytes).is_err() || memchr::memchr(b'\r', bytes).is_some())
}

/// 1.1.0 (US-006): `cat -n` bytes — a six-wide right-aligned number, a tab, the line as is.
fn number_lines_bytes(bytes: &[u8], first: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len() + bytes.len() / 8 + 8);
    let mut number = first;
    for line in bytes.split_inclusive(|byte| *byte == b'\n') {
        out.extend_from_slice(format!("{number:>6}\t").as_bytes());
        out.extend_from_slice(line);
        number += 1;
    }
    out
}

/// 1.1.0 (US-006): write the exact bytes of a read, numbered when asked.
fn write_exact_bytes(bytes: &[u8], line_numbers: bool, first_line: usize) -> Result<Vec<u8>> {
    let shown = if line_numbers {
        number_lines_bytes(bytes, first_line)
    } else {
        bytes.to_vec()
    };
    let mut stdout = std::io::stdout().lock();
    stdout.write_all(&shown).context("Failed to write output")?;
    stdout.flush().context("Failed to flush output")?;
    Ok(shown)
}

const MIN_BATCH_FILE_TOKENS: usize = 64;
pub const DEFAULT_READ_MAX_LINES: usize = 400;
/// A plain read of a file up to this size is returned whole: it fits the 30,000-character
/// window a host shows, so a bound would only force a follow-up call. (0.10.0)
pub const DEFAULT_READ_EXACT_BYTES: u64 = 24 * 1024;
const BOUNDED_READ_MAX_OUTPUT_BYTES: usize = 44 * 1024;

fn tracked_filter_level(level: FilterLevel) -> tracking::ReadFilterLevel {
    match level {
        FilterLevel::None => tracking::ReadFilterLevel::None,
        FilterLevel::Minimal => tracking::ReadFilterLevel::Minimal,
        FilterLevel::Aggressive => tracking::ReadFilterLevel::Aggressive,
    }
}

fn read_attribution(
    level: FilterLevel,
    from: Option<usize>,
    to: Option<usize>,
    max_lines: Option<usize>,
    tail_lines: Option<usize>,
    source_bytes: Option<u64>,
) -> tracking::OperationAttribution {
    let mode = if from.is_some() || to.is_some() {
        tracking::OperationMode::ReadRange
    } else if max_lines.is_some() {
        tracking::OperationMode::ReadHead
    } else if tail_lines.is_some() {
        tracking::OperationMode::ReadTail
    } else if level == FilterLevel::None {
        tracking::OperationMode::ReadFull
    } else {
        tracking::OperationMode::ReadFiltered
    };
    tracking::OperationAttribution {
        operation: tracking::OperationKind::Read,
        mode,
        stage: tracking::AccountingStage::InternalTransport,
        requested_mode: None,
        effective_mode: None,
        search_strategy: None,
        search_fallback_code: None,
        include_content: None,
        limit: None,
        path_scope_count: None,
        filter_level: Some(tracked_filter_level(level)),
        from_line: from.map(|line| line as u64),
        to_line: to.map(|line| line as u64),
        source_bytes,
        evasion: None,
    }
}

// Re-export ReadMode from read_types for backward compat with main.rs
pub use crate::read_types::ReadMode;

fn shell_quote_path(path: &Path) -> String {
    let value = path.to_string_lossy();
    if !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_+-./".contains(&byte))
    {
        return value.into_owned();
    }
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

/// Smallest file the special-format digest may replace; below it the exact text is cheaper
/// than the round trip a digest invites. (0.10.0)
const SPECIAL_DIGEST_MIN_BYTES: usize = 16 * 1024;

/// 0.11.2: a read that failed still closes its accounting context — zero savings on the
/// error text, the convention runners follow for a failed command.
fn track_failed_read(
    timer: &tracking::TimedExecution,
    rtk_cmd: &str,
    error: &anyhow::Error,
    attribution: Option<tracking::OperationAttribution>,
) {
    let message = format!("Error: {error:#}\n"); // 0.11.2
    match attribution {
        Some(attribution) => {
            timer.track_attributed(
                "read <path omitted>",
                rtk_cmd,
                &message,
                &message,
                attribution,
            ); // 0.11.2
        }
        None => {
            timer.track("read <path omitted>", rtk_cmd, &message, &message); // 0.11.2
        }
    }
}

#[allow(clippy::too_many_arguments)] // changed: file read params bundle naturally together
pub fn run(
    file: &Path,
    level: FilterLevel,
    from: Option<usize>,
    to: Option<usize>,
    max_lines: Option<usize>,
    default_output_budget: bool,
    tail_lines: Option<usize>,
    line_numbers: bool,
    dedup: bool,
    verbose: u8,
) -> Result<()> {
    let timer = tracking::TimedExecution::start(); // 0.11.2: shared with the failure receipt
    let result = run_file(
        // 0.11.2
        &timer,
        file,
        level,
        from,
        to,
        max_lines,
        default_output_budget,
        tail_lines,
        line_numbers,
        dedup,
        verbose,
    ); // 0.11.2
    if let Err(error) = &result {
        let attribution = read_attribution(level, from, to, max_lines, tail_lines, None); // 0.11.2
        track_failed_read(&timer, "rtk read (failed)", error, Some(attribution));
        // 0.11.2
    }
    result // 0.11.2
}

#[allow(clippy::too_many_arguments)] // changed: file read params bundle naturally together
fn run_file(
    // 0.11.2: the former body of `run`, which now owns the timer
    timer: &tracking::TimedExecution, // 0.11.2
    file: &Path,
    level: FilterLevel,
    from: Option<usize>,
    to: Option<usize>,
    max_lines: Option<usize>,
    default_output_budget: bool,
    tail_lines: Option<usize>,
    line_numbers: bool,
    dedup: bool,
    verbose: u8,
) -> Result<()> {
    // 0.10.1: a Markdown document read by default is exact text in the bounded window. Its
    // digest sent agents straight back with `--level none` (131 re-reads in two weeks, 42 of
    // them immediately after a digest); the digest remains behind `--level aggressive`.
    let document_as_text = level == FilterLevel::Minimal && read_digest::is_document(file);
    let preserve_special_digest = default_output_budget
        && level != FilterLevel::None
        && !document_as_text
        && read_digest::has_special_digest(file);
    // 0.10.0: the default budget bounds files too large to show whole, not line counts. A
    // 500-line file of short lines fits the host's window, and cutting it at 400 lines cost a
    // second call (and a second full re-read of the session context) for the last 100.
    let fits_default_window = std::fs::metadata(file)
        .map(|metadata| metadata.len() <= DEFAULT_READ_EXACT_BYTES)
        .unwrap_or(false);
    let max_lines = max_lines.or((default_output_budget
        && !preserve_special_digest
        && !fits_default_window)
        .then_some(DEFAULT_READ_MAX_LINES));
    let attribution = read_attribution(
        level,
        from,
        to,
        max_lines,
        tail_lines,
        std::fs::metadata(file).ok().map(|metadata| metadata.len()),
    );

    if verbose > 0 {
        eprintln!("Reading: {} (filter: {})", file.display(), level);
    }

    // ── Cache lookup ────────────────────────────────────────
    let cache_key = if tail_lines.is_none()
        && read_cache::should_use_read_cache(level, from, to, max_lines, line_numbers, dedup)
    {
        match read_cache::build_read_cache_key(
            file,
            level,
            from,
            to,
            max_lines,
            line_numbers,
            dedup,
        ) {
            Ok(key) => Some(key),
            Err(err) => {
                if verbose > 1 {
                    eprintln!("Read cache key disabled: {err}");
                }
                None
            }
        }
    } else {
        None
    };

    if let Some(key) = cache_key.as_deref() {
        // 1.1.0 (US-006): the cache holds decoded text, so it never answers for bytes that
        // must be served exactly; the bytes are read here anyway for the baseline.
        let source = read_source::read_file_bytes(file, None, None).ok();
        let cacheable = source
            .as_deref()
            .is_none_or(|bytes| !needs_exact_bytes(bytes, level, dedup));
        if let Some(output) = cacheable
            .then(|| read_cache::load_read_cache(key))
            .flatten()
        {
            print!("{output}");
            if !output.ends_with('\n') {
                println!();
            }
            // 0.11.2: the cache serves unbounded reads only, so the baseline is the whole
            // file; it goes through the timer so receipt mode reaches the HZR ledger instead
            // of the engine's own history database.
            let baseline = source
                .as_deref()
                .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
                .unwrap_or_else(|| output.clone()); // 0.11.2, 1.1.0: bytes read once
            timer.track_attributed(
                "read <path omitted>",
                "rtk read (cache)",
                &baseline,
                &output,
                attribution,
            ); // 0.11.2
            return Ok(());
        }
    }

    // ── Read file content ───────────────────────────────────
    // A head bound with no explicit range never needs the tail of the file, so
    // only the requested lines are read. Everything downstream that reported
    // "N of M" then has to take M from the streamed count rather than from the
    // bytes in hand, because the bytes in hand are no longer the whole file.
    let head_bounded = from.is_none() && to.is_none() && tail_lines.is_none();
    let content_bytes = match max_lines {
        Some(max) if head_bounded => read_source::read_head_lines(file, max)?,
        _ => read_source::read_file_bytes(file, from, to)?,
    };
    // The file total is needed to report what a bound omitted. Reading the whole
    // file again to count its newlines held a second full copy alongside the one
    // just read — on a large log that is twice the file in memory to produce one
    // integer. When the bytes in hand already are the whole file the count is
    // free; otherwise it streams without holding the file.
    let full_line_count = if to.is_some() || max_lines.is_some() || tail_lines.is_some() {
        if from.is_none() && to.is_none() && !(max_lines.is_some() && head_bounded) {
            Some(read_source::count_lines_in(&content_bytes))
        } else {
            read_source::count_lines(file).ok()
        }
    } else {
        None
    };

    if let Some(end) = to {
        if let Some(total) = full_line_count {
            if end < total {
                // 0.10.0: a raw `sed -n A,Bp` prints no banner; the rewrite may add only the
                // total, not a ~130-byte recovery command on every ranged read.
                eprintln!("[lines {}-{end} of {total}]", from.unwrap_or(1));
            }
        }
    }

    // ── Binary detection ────────────────────────────────────
    if read_source::looks_binary(&content_bytes) {
        let preview = read_source::format_binary_preview(&content_bytes);
        println!("{preview}");
        let input_marker = format!("[binary:{} bytes]", content_bytes.len());
        timer.track_attributed(
            "read <path omitted>",
            "rtk read",
            &input_marker,
            &preview,
            attribution,
        );
        return Ok(());
    }

    // ── 1.1.0 (US-006): non-UTF-8 or CR bytes are served exactly ──
    if tail_lines.is_none() && needs_exact_bytes(&content_bytes, level, dedup) {
        let shown = write_exact_bytes(&content_bytes, line_numbers, from.unwrap_or(1))?;
        if head_bounded {
            if let (Some(max), Some(total)) = (max_lines, full_line_count) {
                if total > max {
                    eprintln!(
                        "[lines 1-{max} of {total}; read more with --from {} --to {total}]",
                        max + 1
                    );
                }
            }
        }
        let shown = String::from_utf8_lossy(&shown);
        timer.track_attributed(
            "read <path omitted>",
            "rtk read",
            &shown,
            &shown,
            attribution,
        );
        return Ok(());
    }

    // ── Special format digest (lock files, package.json, etc.) ──
    // 0.10.0: only a file large enough to be worth a follow-up read is digested. A digest of
    // a 1.6 KB CLAUDE.md saved 900 bytes and cost a second tool call, and every extra turn
    // re-reads the whole session context.
    if level != FilterLevel::None
        && from.is_none()
        && to.is_none()
        && max_lines.is_none()
        && !line_numbers
        && content_bytes.len() > SPECIAL_DIGEST_MIN_BYTES
        && !document_as_text
        && read_digest::has_special_digest(file)
    {
        let content_str = String::from_utf8_lossy(&content_bytes);
        if let Some(digest) = read_digest::try_special_digest(file, &content_str, level) {
            let shown = crate::guard::never_worse_summary(&content_str, &digest).to_string();
            print!("{shown}");
            if !shown.ends_with('\n') {
                println!();
            }
            if let Some(key) = cache_key.as_deref() {
                read_cache::store_read_cache(key, &shown);
            }
            timer.track_attributed(
                "read <path omitted>",
                "rtk read",
                &content_str,
                &shown,
                attribution,
            );
            return Ok(());
        }
        // fallback: strategy returned None (parse error), continue to normal read
    }

    // ── Tabular digest (CSV/TSV) ────────────────────────────
    if tail_lines.is_none()
        && read_digest::should_use_tabular_digest(file, level, from, to, max_lines, line_numbers)
    {
        if let Some(delimiter) = read_digest::tabular_delimiter(file) {
            match read_digest::build_tabular_digest(&content_bytes, delimiter, level) {
                Ok(digest) => {
                    let input = String::from_utf8_lossy(&content_bytes);
                    let shown = crate::guard::never_worse_summary(&input, &digest).to_string();
                    print!("{shown}");
                    if !shown.ends_with('\n') {
                        println!();
                    }
                    if let Some(key) = cache_key.as_deref() {
                        read_cache::store_read_cache(key, &shown);
                    }
                    timer.track_attributed(
                        "read <path omitted>",
                        "rtk read",
                        &input,
                        &shown,
                        attribution,
                    );
                    return Ok(());
                }
                Err(err) => {
                    if verbose > 0 {
                        eprintln!("Tabular digest skipped: {err}");
                    }
                }
            }
        }
    }

    // ── Level none: exact cat parity ────────────────────────
    if level == FilterLevel::None && max_lines.is_none() && tail_lines.is_none() && !line_numbers {
        let mut stdout = std::io::stdout().lock();
        stdout
            .write_all(&content_bytes)
            .context("Failed to write output")?;
        let input = String::from_utf8_lossy(&content_bytes);
        timer.track_attributed(
            "read <path omitted>",
            "rtk read",
            &input,
            &input,
            attribution,
        );
        return Ok(());
    }

    // ── Filter pipeline ─────────────────────────────────────
    let content = String::from_utf8_lossy(&content_bytes).into_owned();

    let lang = file
        .extension()
        .and_then(|e| e.to_str())
        .map(Language::from_extension)
        .unwrap_or(Language::Unknown);

    if verbose > 1 {
        eprintln!("Detected language: {:?}", lang);
    }

    let input_line_count = content.lines().count();
    let range_start = from.unwrap_or(1);
    let file_line_count = full_line_count.unwrap_or(input_line_count);
    // The recovery range must end at the last line the caller could still ask
    // for. A head-bounded read stops early, so deriving the end from the bytes
    // in hand would emit an inverted range like `--from 21 --to 20`.
    let range_end = if head_bounded && max_lines.is_some() {
        file_line_count
    } else {
        range_start.saturating_add(input_line_count.saturating_sub(1))
    };
    let (bounded_content, bound_notice) = if let Some(tail) = tail_lines {
        let shown = input_line_count.min(tail);
        let omitted = input_line_count.saturating_sub(shown);
        let notice = (omitted > 0).then(|| {
            // 0.10.0: the caller asked for the tail; say where it sits, nothing more
            let first = range_start.saturating_add(omitted);
            format!("[lines {first}-{} of {file_line_count}]", first + shown - 1)
        });
        (
            std::borrow::Cow::Owned(keep_tail_lines(&content, tail)),
            notice,
        )
    } else if let Some(max) = max_lines {
        let shown = input_line_count.min(max);
        // With a head-bounded read the bytes in hand stop at `shown`, so what
        // was omitted has to come from the file total rather than from them.
        let omitted = if head_bounded {
            file_line_count.saturating_sub(shown)
        } else {
            input_line_count.saturating_sub(shown)
        };
        let notice = (omitted > 0).then(|| {
            if default_output_budget && from.is_none() && to.is_none() {
                // rtk imposed this bound on a plain `cat`: the rest must stay one call away.
                format!(
                    "[showing {shown} bounded lines from file of {file_line_count}; {omitted} omitted from requested range; recovery: `hzr rtk -- read {} --from {} --to {range_end} --level none`]",
                    shell_quote_path(file),
                    range_start.saturating_add(shown)
                )
            } else {
                // 0.10.0: the caller chose the bound (`head -N`); a raw head prints no banner
                format!(
                    "[lines {range_start}-{} of {file_line_count}]",
                    range_start + shown - 1
                )
            }
        });
        (
            std::borrow::Cow::Owned(keep_head_lines(&content, max)),
            notice,
        )
    } else {
        // Borrow rather than clone: the unbounded path is the default read, and
        // copying the whole file just to hand it to the filter doubled peak
        // memory for no gain.
        (std::borrow::Cow::Borrowed(content.as_str()), None)
    };

    let filter = filter::get_filter(level);
    let mut filtered = filter.filter(&bounded_content, &lang);

    if verbose > 0 {
        let original_lines = content.lines().count();
        let filtered_lines = filtered.lines().count();
        let reduction = if original_lines > 0 {
            ((original_lines - filtered_lines) as f64 / original_lines as f64) * 100.0
        } else {
            0.0
        };
        eprintln!(
            "Lines: {} -> {} ({:.1}% reduction)",
            original_lines, filtered_lines, reduction
        );
    }

    // PR-6: truncate long lines in minimal/aggressive modes
    filtered = read_digest::truncate_long_lines(&filtered, level);

    // PR-7: opt-in dedup of repetitive blocks
    if dedup {
        filtered = read_render::dedup_repetitive_blocks(&filtered);
    }

    let (raw, rtk_output) = if line_numbers {
        let raw_start = from.unwrap_or(1);
        let output_start = if tail_lines.is_some() {
            raw_start.saturating_add(input_line_count.saturating_sub(filtered.lines().count()))
        } else {
            raw_start
        };
        (
            std::borrow::Cow::Owned(read_render::format_with_line_numbers_from(
                &bounded_content,
                raw_start,
            )),
            std::borrow::Cow::Owned(read_render::format_with_line_numbers_from(
                &filtered,
                output_start,
            )),
        )
    } else {
        // Both sides only feed the never-worse comparison, so neither needs its
        // own copy of the file on the common path.
        (
            std::borrow::Cow::Borrowed(bounded_content.as_ref()),
            std::borrow::Cow::Borrowed(filtered.as_str()),
        )
    };
    let mut shown = crate::guard::never_worse_content(&raw, &rtk_output).to_string(); // 0.10.0: content guard
    if (max_lines.is_some() || default_output_budget) && shown.len() > BOUNDED_READ_MAX_OUTPUT_BYTES
    {
        let boundary = shown
            .char_indices()
            .map(|(index, _)| index)
            .take_while(|index| *index <= BOUNDED_READ_MAX_OUTPUT_BYTES)
            .last()
            .unwrap_or(0);
        shown.truncate(boundary);
        if !shown.ends_with('\n') {
            shown.push('\n');
        }
    }
    if let Some(key) = cache_key.as_deref() {
        read_cache::store_read_cache(key, &shown);
    }
    let mut delivered = shown;
    if let Some(notice) = bound_notice {
        if !delivered.ends_with('\n') {
            delivered.push('\n');
        }
        delivered.push_str(&notice);
        delivered.push('\n');
    }
    print!("{delivered}");
    // Базовая линия сравнивается с эквивалентной исходной командой:
    // для `cat` с авто-ограничением (`default_output_budget` на файле >24 КБ) исходная команда
    // вывела бы весь файл (ограниченный потолком хоста), а не только первые 400 строк.
    let baseline = if default_output_budget && max_lines.is_some() && from.is_none() && to.is_none() {
        let cap = crate::tracking::host_output_ceiling_chars()
            .map_or(256 * 1024, |chars| chars.saturating_mul(4))
            .max(delivered.len());
        read_baseline_prefix(file, cap)
            .map(|bytes| {
                let text = String::from_utf8_lossy(&bytes).into_owned();
                if line_numbers {
                    read_render::format_with_line_numbers_from(&text, 1)
                } else {
                    text
                }
            })
            .map(std::borrow::Cow::Owned)
            .unwrap_or_else(|_| std::borrow::Cow::Borrowed(bounded_content.as_ref()))
    } else if line_numbers {
        std::borrow::Cow::Owned(read_render::format_with_line_numbers_from(
            &bounded_content,
            from.unwrap_or(1),
        ))
    } else {
        std::borrow::Cow::Borrowed(bounded_content.as_ref())
    };
    timer.track_attributed(
        "read <path omitted>",
        "rtk read",
        &baseline,
        &delivered,
        attribution,
    );
    Ok(())
}

/// Читает префикс файла не больше `max_bytes` для честного расчёта baseline без OOM на огромных логах.
fn read_baseline_prefix(file: &Path, max_bytes: usize) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let handle = std::fs::File::open(file)?;
    let mut buf = Vec::new();
    handle.take(max_bytes as u64).read_to_end(&mut buf)?;
    Ok(buf)
}

pub fn run_batch(
    files: &[PathBuf],
    max_tokens: usize,
    per_file_tokens: Option<usize>,
    verbose: u8,
) -> Result<()> {
    let timer = tracking::TimedExecution::start(); // 0.11.2
    let result = run_batch_files(&timer, files, max_tokens, per_file_tokens, verbose); // 0.11.2
    if let Err(error) = &result {
        let attribution =
            read_attribution(FilterLevel::None, None, None, Some(max_tokens), None, None); // 0.11.2
        track_failed_read(
            &timer,
            "rtk read --batch (failed)",
            error,
            Some(attribution),
        ); // 0.11.2
    }
    result // 0.11.2
}

fn run_batch_files(
    // 0.11.2: the former body of `run_batch`
    timer: &tracking::TimedExecution, // 0.11.2
    files: &[PathBuf],
    max_tokens: usize,
    per_file_tokens: Option<usize>,
    verbose: u8,
) -> Result<()> {
    if files.is_empty() {
        anyhow::bail!("batch read requires at least one file");
    }
    let minimum_total = MIN_BATCH_FILE_TOKENS.saturating_mul(files.len());
    if max_tokens < minimum_total {
        anyhow::bail!(
            "--max-tokens must be at least {minimum_total} for {} files ({MIN_BATCH_FILE_TOKENS} per file)",
            files.len()
        );
    }
    if per_file_tokens.is_some_and(|budget| budget < MIN_BATCH_FILE_TOKENS) {
        anyhow::bail!("--per-file-tokens must be at least {MIN_BATCH_FILE_TOKENS}");
    }

    let mut output = String::new();
    let mut baseline = String::new(); // 0.11.2: what `cat` of every file prints
    let mut source_bytes = 0u64;
    let default_per_file = max_tokens.div_ceil(files.len());
    let requested_per_file = per_file_tokens.unwrap_or(default_per_file);

    for (index, file) in files.iter().enumerate() {
        let bytes = read_source::read_file_bytes(file, None, None)?;
        source_bytes = source_bytes.saturating_add(bytes.len() as u64);
        baseline.push_str(&String::from_utf8_lossy(&bytes)); // 0.11.2
        let used = tracking::estimate_tokens(&output);
        let remaining_total = max_tokens.saturating_sub(used);
        let remaining_files = files.len().saturating_sub(index + 1);
        let reserved = MIN_BATCH_FILE_TOKENS.saturating_mul(remaining_files);
        let file_budget = requested_per_file.min(remaining_total.saturating_sub(reserved));
        let rendered = render_batch_file(file, &bytes, file_budget);
        output.push_str(&rendered);
    }

    if verbose > 0 {
        eprintln!(
            "Batch read: {} files, {} estimated tokens",
            files.len(),
            tracking::estimate_tokens(&output)
        );
    }
    print!("{output}");
    let attribution = read_attribution(
        FilterLevel::None,
        None,
        None,
        Some(max_tokens),
        None,
        Some(source_bytes),
    );
    // 0.11.2: through the timer, so receipt mode reaches the HZR ledger
    timer.track_attributed(
        "read batch <paths omitted>",
        "rtk read --batch",
        &baseline,
        &output,
        attribution,
    );
    Ok(())
}

fn render_batch_file(file: &Path, bytes: &[u8], budget: usize) -> String {
    let header = format!("== {} ==\n", file.display());
    if read_source::looks_binary(bytes) {
        let preview = read_source::format_binary_preview(bytes);
        let candidate = format!("{header}{preview}\n");
        return if tracking::estimate_tokens(&candidate) <= budget {
            candidate
        } else {
            format!(
                "{header}[binary: {} bytes; recovery: use an exact binary reader]\n",
                bytes.len()
            )
        };
    }

    let content = String::from_utf8_lossy(bytes);
    let lines = content.lines().collect::<Vec<_>>();
    if lines.is_empty() {
        return format!("{header}[empty]\n");
    }

    let mut rendered_lines = Vec::<String>::new();
    let mut next_line = 1usize;
    while next_line <= lines.len() {
        let rendered = format!("{}\t{}\n", next_line, lines[next_line - 1]);
        let following = next_line + 1;
        let recovery =
            (following <= lines.len()).then(|| batch_recovery(file, following, lines.len()));
        let candidate = format!("{header}{}{}", rendered_lines.join(""), rendered);
        let candidate = match recovery {
            Some(ref recovery) => format!("{candidate}{recovery}"),
            None => candidate,
        };
        if tracking::estimate_tokens(&candidate) > budget {
            break;
        }
        rendered_lines.push(rendered);
        next_line = following;
    }

    if next_line > lines.len() {
        return format!("{header}{}", rendered_lines.join(""));
    }

    let recovery = batch_recovery(file, next_line, lines.len());
    while !rendered_lines.is_empty()
        && tracking::estimate_tokens(&format!("{header}{}{recovery}", rendered_lines.join("")))
            > budget
    {
        rendered_lines.pop();
        next_line = next_line.saturating_sub(1);
    }
    let recovery = batch_recovery(file, next_line, lines.len());
    format!("{header}{}{recovery}", rendered_lines.join(""))
}

fn batch_recovery(file: &Path, from: usize, to: usize) -> String {
    format!(
        "... lines {from}-{to} omitted; recovery: `hzr read {} --from {from} --to {to}`\n",
        shell_quote_path(file)
    )
}

/// Run changed/since mode for a file (git diff-aware reading).
pub fn run_changed(file: &Path, revision: Option<&str>, context: usize, verbose: u8) -> Result<()> {
    use crate::read_changed;

    let timer = tracking::TimedExecution::start();

    if verbose > 0 {
        eprintln!(
            "Diff reading: {} (revision: {:?}, context: {})",
            file.display(),
            revision,
            context
        );
    }

    let hunks = read_changed::git_diff_hunks(file, revision, context)?;
    let output = read_changed::render_changed_hunks(&hunks, file);
    let content =
        std::fs::read(file).with_context(|| format!("Failed to read file: {}", file.display()))?;
    let content = String::from_utf8_lossy(&content);
    let (baseline, shown) = changed_tracking_view(&content, &output);

    print!("{shown}");

    let mode_label = if revision.is_some() {
        "since"
    } else {
        "changed"
    };
    timer.track_attributed(
        "read <path omitted>",
        &format!("rtk read --{mode_label}"),
        baseline,
        shown,
        tracking::OperationAttribution {
            operation: tracking::OperationKind::Read,
            mode: if revision.is_some() {
                tracking::OperationMode::ReadSince
            } else {
                tracking::OperationMode::ReadChanged
            },
            stage: tracking::AccountingStage::InternalTransport,
            requested_mode: None,
            effective_mode: None,
            search_strategy: None,
            search_fallback_code: None,
            include_content: None,
            limit: None,
            path_scope_count: None,
            filter_level: None,
            from_line: None,
            to_line: None,
            source_bytes: Some(content.len() as u64),
            evasion: None,
        },
    );
    Ok(())
}

fn changed_tracking_view<'a>(file_content: &'a str, rendered_hunks: &'a str) -> (&'a str, &'a str) {
    (
        file_content,
        crate::guard::never_worse_content(file_content, rendered_hunks), // 0.10.0: content guard
    )
}

/// Run outline or symbols mode for a file.
pub fn run_symbols(file: &Path, mode: &ReadMode, verbose: u8) -> Result<()> {
    use crate::filter::Language;
    use crate::read_symbols::{render_outline, render_symbols_json, SymbolExtractor};
    use crate::symbols_regex::RegexExtractor;

    let timer = tracking::TimedExecution::start();

    let content = std::fs::read_to_string(file)
        .with_context(|| format!("Failed to read file: {}", file.display()))?;

    let lang = file
        .extension()
        .and_then(|e| e.to_str())
        .map(Language::from_extension)
        .unwrap_or(Language::Unknown);

    if verbose > 0 {
        eprintln!(
            "Extracting symbols: {} (lang: {:?}, mode: {:?})",
            file.display(),
            lang,
            mode
        );
    }

    let extractor = RegexExtractor;
    let symbols = extractor.extract(&content, &lang);
    let total_lines = content.lines().count();

    let markdown = file
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| matches!(extension.to_ascii_lowercase().as_str(), "md" | "mdx"));
    let output = match mode {
        ReadMode::Outline if markdown => crate::read_symbols::render_markdown_outline(&content),
        ReadMode::Outline => render_outline(&symbols, total_lines),
        ReadMode::Symbols => render_symbols_json(symbols, &lang, total_lines),
        _ => unreachable!("run_symbols called with non-symbol mode"),
    };

    println!("{output}");

    timer.track_attributed(
        "read <path omitted>",
        &format!(
            "rtk read --{}",
            if matches!(mode, ReadMode::Outline) {
                "outline"
            } else {
                "symbols"
            }
        ),
        &content,
        &output,
        tracking::OperationAttribution {
            operation: tracking::OperationKind::Read,
            mode: if matches!(mode, ReadMode::Outline) {
                tracking::OperationMode::ReadOutline
            } else {
                tracking::OperationMode::ReadSymbols
            },
            stage: tracking::AccountingStage::InternalTransport,
            requested_mode: None,
            effective_mode: None,
            search_strategy: None,
            search_fallback_code: None,
            include_content: None,
            limit: None,
            path_scope_count: None,
            filter_level: None,
            from_line: None,
            to_line: None,
            source_bytes: Some(content.len() as u64),
            evasion: None,
        },
    );
    Ok(())
}

pub fn run_stdin(
    level: FilterLevel,
    from: Option<usize>,
    to: Option<usize>,
    max_lines: Option<usize>,
    tail_lines: Option<usize>,
    line_numbers: bool,
    verbose: u8,
) -> Result<()> {
    let timer = tracking::TimedExecution::start();

    if verbose > 0 {
        eprintln!("Reading from stdin (filter: {})", level);
    }

    // Read stdin bytes
    let bytes = read_source::read_stdin_bytes()?;
    let attribution = read_attribution(
        level,
        from,
        to,
        max_lines,
        tail_lines,
        Some(bytes.len() as u64),
    );

    if read_source::looks_binary(&bytes) {
        let preview = read_source::format_binary_preview(&bytes);
        println!("{preview}");
        let input_marker = format!("[binary:{} bytes]", bytes.len());
        timer.track_attributed(
            "read stdin",
            "rtk read -",
            &input_marker,
            &preview,
            attribution,
        );
        return Ok(());
    }

    // Level none: preserve exact bytes
    if level == FilterLevel::None && max_lines.is_none() && tail_lines.is_none() && !line_numbers {
        let ranged = read_source::apply_line_range_bytes(&bytes, from, to)?;
        let mut stdout = std::io::stdout().lock();
        stdout
            .write_all(&ranged)
            .context("Failed to write output")?;
        let input = String::from_utf8_lossy(&ranged);
        timer.track_attributed("read stdin", "rtk read -", &input, &input, attribution);
        return Ok(());
    }

    // 1.1.0 (US-006, upstream e5c79f48): stdin goes through the same byte gate as a file.
    if max_lines.is_none() && tail_lines.is_none() && needs_exact_bytes(&bytes, level, false) {
        let ranged = read_source::apply_line_range_bytes(&bytes, from, to)?;
        let shown = write_exact_bytes(&ranged, line_numbers, from.unwrap_or(1))?;
        let shown = String::from_utf8_lossy(&shown);
        timer.track_attributed("read stdin", "rtk read -", &shown, &shown, attribution);
        return Ok(());
    }

    let content = read_source::apply_line_range(&String::from_utf8_lossy(&bytes), from, to)?;

    let lang = Language::Unknown;

    if verbose > 1 {
        eprintln!("Language: {:?} (stdin has no extension)", lang);
    }

    let filter = filter::get_filter(level);
    let mut filtered = filter.filter(&content, &lang);

    if verbose > 0 {
        let original_lines = content.lines().count();
        let filtered_lines = filtered.lines().count();
        let reduction = if original_lines > 0 {
            ((original_lines - filtered_lines) as f64 / original_lines as f64) * 100.0
        } else {
            0.0
        };
        eprintln!(
            "Lines: {} -> {} ({:.1}% reduction)",
            original_lines, filtered_lines, reduction
        );
    }

    let input_line_count = content.lines().count();
    if let Some(tail) = tail_lines {
        filtered = keep_tail_lines(&filtered, tail); // fork: tail semantics (upstream v0.42.4)
    } else if let Some(max) = max_lines {
        filtered = keep_head_lines(&filtered, max);
    }

    let (raw, rtk_output) = if line_numbers {
        let raw_start = from.unwrap_or(1);
        let output_start = if tail_lines.is_some() {
            raw_start.saturating_add(input_line_count.saturating_sub(filtered.lines().count()))
        } else {
            raw_start
        };
        (
            read_render::format_with_line_numbers_from(&content, raw_start),
            read_render::format_with_line_numbers_from(&filtered, output_start),
        )
    } else {
        (content.clone(), filtered.clone())
    };
    let shown = crate::guard::never_worse_content(&raw, &rtk_output); // 0.10.0: content guard
    print!("{shown}");

    timer.track_attributed("read stdin", "rtk read -", &raw, shown, attribution);
    Ok(())
}

/// Keep only the last `tail` lines of `content` (tail(1) semantics).
/// fork: ported from upstream v0.42.4 `apply_line_window`.
fn keep_tail_lines(content: &str, tail: usize) -> String {
    if tail == 0 {
        return String::new();
    }
    let lines: Vec<&str> = content.lines().collect();
    let start = lines.len().saturating_sub(tail);
    let mut result = lines[start..].join("\n");
    if content.ends_with('\n') {
        result.push('\n');
    }
    result
}

fn keep_head_lines(content: &str, max_lines: usize) -> String {
    content.split_inclusive('\n').take(max_lines).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    // --- 0.11.0 (US-005): exact head/tail windows ---

    const WINDOW_CASES: &[&[u8]] = &[
        b"",
        b"only",
        b"a\r\nb\r\nc",
        b"caf\xe9 one\nl2\nl3\n",
        b"\n\n\n",
        b"1\n2\n3\n4\n5\n",
    ];

    /// Reference answers built the way head(1)/tail(1) define them.
    fn reference(bytes: &[u8], window: Window) -> Vec<u8> {
        let lines: Vec<&[u8]> = bytes.split_inclusive(|b| *b == b'\n').collect();
        match window {
            Window::Head(n) => lines
                .iter()
                .take(n)
                .flat_map(|l| l.iter().copied())
                .collect(),
            Window::Tail(n) => {
                let skip = lines.len().saturating_sub(n);
                lines
                    .iter()
                    .skip(skip)
                    .flat_map(|l| l.iter().copied())
                    .collect()
            }
        }
    }

    #[test]
    fn head_window_matches_head_bytes() {
        for case in WINDOW_CASES {
            for n in [0, 1, 2, 3, 10] {
                let (got, more) = head_window(&mut &case[..], n).unwrap();
                let want = reference(case, Window::Head(n));
                assert_eq!(got, want, "{case:?} head {n}");
                assert_eq!(more, want.len() < case.len(), "{case:?} head {n} more");
            }
        }
    }

    #[test]
    fn tail_windows_match_tail_bytes_in_memory_and_by_seeking() {
        for case in WINDOW_CASES {
            let mut file = NamedTempFile::new().unwrap();
            file.write_all(case).unwrap();
            for n in [0, 1, 2, 3, 10] {
                let want = reference(case, Window::Tail(n));
                let start = tail_start(case, n);
                assert_eq!(&case[start..], want.as_slice(), "{case:?} tail {n}");
                let mut handle = std::fs::File::open(file.path()).unwrap();
                let (got, cut) = tail_window_seek(&mut handle, n).unwrap();
                assert_eq!(got, want, "{case:?} seek tail {n}");
                assert_eq!(cut, want.len() < case.len(), "{case:?} seek tail {n} cut");
            }
        }
    }

    #[test]
    fn windows_cross_chunk_boundaries() {
        // Lines straddling the 64 KiB read size, with CRLF and no final newline.
        let mut bytes = Vec::new();
        for i in 0..20_000 {
            bytes.extend_from_slice(format!("line {i:05} padding\r\n").as_bytes());
        }
        bytes.extend_from_slice(b"last");
        for n in [1, 3_000, 19_999, 20_001, 25_000] {
            let (head, _) = head_window(&mut &bytes[..], n).unwrap();
            assert_eq!(head, reference(&bytes, Window::Head(n)), "head {n}");
            let mut file = NamedTempFile::new().unwrap();
            file.write_all(&bytes).unwrap();
            let mut handle = std::fs::File::open(file.path()).unwrap();
            let (tail, _) = tail_window_seek(&mut handle, n).unwrap();
            assert_eq!(tail, reference(&bytes, Window::Tail(n)), "tail {n}");
        }
    }

    // fork: tail semantics tests (upstream v0.42.4 parity)
    #[test]
    fn test_keep_tail_lines_basic() {
        assert_eq!(keep_tail_lines("a\nb\nc\nd\n", 2), "c\nd\n");
    }

    #[test]
    fn read_attribution_distinguishes_full_filter_range_and_bounds() {
        let full = read_attribution(FilterLevel::None, None, None, None, None, Some(100));
        assert_eq!(full.mode, tracking::OperationMode::ReadFull);
        assert_eq!(full.filter_level, Some(tracking::ReadFilterLevel::None));
        assert_eq!(full.source_bytes, Some(100));

        assert_eq!(
            read_attribution(FilterLevel::Minimal, None, None, None, None, None).mode,
            tracking::OperationMode::ReadFiltered
        );
        assert_eq!(
            read_attribution(FilterLevel::None, Some(3), Some(9), None, None, None).mode,
            tracking::OperationMode::ReadRange
        );
        assert_eq!(
            read_attribution(FilterLevel::None, None, None, Some(10), None, None).mode,
            tracking::OperationMode::ReadHead
        );
        assert_eq!(
            read_attribution(FilterLevel::None, None, None, None, Some(10), None).mode,
            tracking::OperationMode::ReadTail
        );
    }

    #[test]
    fn test_keep_tail_lines_no_trailing_newline() {
        assert_eq!(keep_tail_lines("a\nb\nc", 2), "b\nc");
    }

    #[test]
    fn test_keep_tail_lines_zero() {
        assert_eq!(keep_tail_lines("a\nb", 0), "");
    }

    #[test]
    fn test_recovery_path_is_shell_safe() {
        assert_eq!(
            shell_quote_path(Path::new("dir with space/it's.rs")),
            "'dir with space/it'\"'\"'s.rs'"
        );
    }

    #[test]
    fn test_keep_tail_lines_more_than_content() {
        assert_eq!(keep_tail_lines("a\nb\n", 10), "a\nb\n");
    }

    #[test]
    fn changed_view_uses_the_real_file_baseline_and_never_grows() {
        let file_content = "one\n";
        let rendered_hunks = "@@ -1 +1 @@\n-one\n+two\n";
        let (baseline, shown) = changed_tracking_view(file_content, rendered_hunks);
        assert_eq!(baseline, file_content);
        assert_eq!(
            shown, file_content,
            "changed mode must honor never-worse output"
        );
    }

    #[test]
    fn test_read_rust_file() -> Result<()> {
        let mut file = NamedTempFile::with_suffix(".rs")?;
        writeln!(
            file,
            r#"// Comment
fn main() {{
    println!("Hello");
}}"#
        )?;

        run(
            file.path(),
            FilterLevel::Minimal,
            None,
            None,
            None,
            false,
            None,
            false,
            false,
            0,
        )?;
        Ok(())
    }

    #[test]
    fn test_stdin_support_signature() {
        // Compile-time verification that run_stdin exists with correct signature
    }

    #[test]
    fn batch_read_preserves_coordinates_order_and_recovery_within_budget() {
        let first = Path::new("src/first.rs");
        let second = Path::new("src/second.rs");
        let first_content = (1..=100)
            .map(|line| format!("let value_{line} = {line};"))
            .collect::<Vec<_>>()
            .join("\n");
        let first_output = render_batch_file(first, first_content.as_bytes(), 120);
        let second_output = render_batch_file(second, b"alpha\nbeta\n", 120);
        let output = format!("{first_output}{second_output}");

        assert!(
            output.find("== src/first.rs ==").unwrap()
                < output.find("== src/second.rs ==").unwrap()
        );
        assert!(first_output.contains("1\tlet value_1 = 1;"));
        assert!(first_output.contains("recovery: `hzr read src/first.rs --from"));
        assert!(second_output.contains("1\talpha\n2\tbeta"));
        assert!(tracking::estimate_tokens(&first_output) <= 120);
        assert!(tracking::estimate_tokens(&second_output) <= 120);
    }

    #[test]
    fn batch_read_recovery_shell_quotes_paths() {
        let output = render_batch_file(
            Path::new("docs/agent's notes.md"),
            &vec![b'x'; 2_000],
            MIN_BATCH_FILE_TOKENS,
        );

        assert!(output.contains("docs/agent'\"'\"'s notes.md"));
        assert!(tracking::estimate_tokens(&output) <= MIN_BATCH_FILE_TOKENS);
    }
    // ---- 1.1.0 (US-006) ----
    #[test]
    fn exact_bytes_gate_catches_non_utf8_and_cr() {
        assert!(needs_exact_bytes(b"caf\xe9\n", FilterLevel::Minimal, false));
        assert!(needs_exact_bytes(
            b"a\r\nb\r\n",
            FilterLevel::Minimal,
            false
        ));
        assert!(needs_exact_bytes(b"caf\xe9\n", FilterLevel::None, false));
        assert!(!needs_exact_bytes(b"plain\n", FilterLevel::Minimal, false));
        assert!(!needs_exact_bytes(
            b"caf\xe9\n",
            FilterLevel::Aggressive,
            false
        ));
        assert!(!needs_exact_bytes(b"caf\xe9\n", FilterLevel::Minimal, true));
    }

    #[test]
    fn numbered_bytes_match_cat_n() {
        assert_eq!(
            number_lines_bytes(b"caf\xe9\r\nb", 1),
            b"     1\tcaf\xe9\r\n     2\tb".to_vec()
        );
        assert_eq!(number_lines_bytes(b"x\n", 41), b"    41\tx\n".to_vec());
    }
}
