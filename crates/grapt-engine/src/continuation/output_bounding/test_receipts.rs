//! Deterministic test-runner receipt detection (`cargo test`, `cargo nextest`,
//! `pytest`, `jest`/`vitest`, `go test`) and failure diagnostic prioritization.

use std::borrow::Cow;

#[derive(Debug, PartialEq, Eq)]
pub(super) struct TestPassReceipt {
    pub(super) runner: &'static str,
    pub(super) passed: u64,
    pub(super) skipped: u64,
}

fn strip_ansi(input: &str) -> Cow<'_, str> {
    if !input.as_bytes().contains(&0x1b) {
        return Cow::Borrowed(input);
    }
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' && chars.peek() == Some(&'[') {
            let _ = chars.next();
            for next in chars.by_ref() {
                if ('@'..='~').contains(&next) {
                    break;
                }
            }
        } else {
            out.push(ch);
        }
    }
    Cow::Owned(out)
}

fn has_disqualifying_line(lines: &[Cow<'_, str>]) -> bool {
    for raw in lines {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if line.contains("panicked at")
            || line.contains("FAILED")
            || line.contains("--- FAIL:")
            || line.starts_with("FAIL\t")
            || line.starts_with("FAIL ")
            || line.starts_with("FAIL [")
            || line.starts_with("TIMEOUT [")
            || line.starts_with("LEAK [")
            || line.starts_with("warning:")
            || line.starts_with("warning[")
            || line.starts_with("error:")
            || line.starts_with("error[")
            || line.contains("AssertionError")
            || line.contains("Traceback (most recent call last)")
            || line.contains("warnings summary")
            || line.contains("DeprecationWarning")
            || line.contains("UserWarning")
            || line.contains("Segmentation fault")
            || line.contains("SIGSEGV")
            || line.contains("SIGABRT")
        {
            return true;
        }
    }
    false
}

pub(super) fn detect_clean_pass(body: &str) -> Option<TestPassReceipt> {
    let lines: Vec<Cow<'_, str>> = body.lines().map(strip_ansi).collect();
    if lines.is_empty() || has_disqualifying_line(&lines) {
        return None;
    }
    detect_cargo_test(&lines)
        .or_else(|| detect_cargo_nextest(&lines))
        .or_else(|| detect_pytest(&lines))
        .or_else(|| detect_jest_or_vitest(&lines))
        .or_else(|| detect_go_test(&lines))
}

fn parse_count_before(segment: &str, keyword: &str) -> Option<u64> {
    let before = segment.trim().strip_suffix(keyword)?.trim();
    before.split_whitespace().last()?.parse().ok()
}

fn is_cargo_build_line(trimmed: &str) -> bool {
    [
        "Compiling ",
        "Checking ",
        "Finished ",
        "Running ",
        "Doc-tests ",
        "Blocking ",
        "Fresh ",
        "Dirty ",
        "Downloading ",
        "Downloaded ",
        "Locking ",
        "Updating ",
        "Executable ",
    ]
    .iter()
    .any(|prefix| trimmed.starts_with(prefix))
}

fn detect_cargo_test(lines: &[Cow<'_, str>]) -> Option<TestPassReceipt> {
    let mut saw_running = false;
    let mut suites = 0u64;
    let mut passed = 0u64;
    let mut skipped = 0u64;
    let mut last_non_empty = "";

    for raw in lines {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        last_non_empty = trimmed;
        if let Some(rest) = trimmed.strip_prefix("test result:") {
            let after_ok = rest.trim().strip_prefix("ok.")?;
            let mut suite_passed = None;
            let mut suite_failed = None;
            let mut suite_ignored = 0u64;
            for part in after_ok.split(';') {
                if let Some(v) = parse_count_before(part, "passed") {
                    suite_passed = Some(v);
                } else if let Some(v) = parse_count_before(part, "failed") {
                    suite_failed = Some(v);
                } else if let Some(v) = parse_count_before(part, "ignored") {
                    suite_ignored = v;
                }
            }
            if suite_failed != Some(0) {
                return None;
            }
            passed = passed.checked_add(suite_passed?)?;
            skipped = skipped.checked_add(suite_ignored)?;
            suites += 1;
            continue;
        }
        if trimmed.starts_with("running ") && trimmed.contains(" test") {
            saw_running = true;
            continue;
        }
        if trimmed.starts_with("test ")
            && (trimmed.ends_with("... ok") || trimmed.ends_with("... ignored"))
        {
            continue;
        }
        if is_cargo_build_line(trimmed) {
            continue;
        }
        return None;
    }

    if saw_running && suites > 0 && passed > 0 && last_non_empty.starts_with("test result: ok.") {
        Some(TestPassReceipt {
            runner: "cargo test",
            passed,
            skipped,
        })
    } else {
        None
    }
}

fn detect_cargo_nextest(lines: &[Cow<'_, str>]) -> Option<TestPassReceipt> {
    let mut saw_pass = false;
    let mut summary: Option<(u64, u64)> = None;
    let mut last_non_empty = "";

    for raw in lines {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        last_non_empty = trimmed;
        if trimmed.starts_with("Summary [") {
            let after_colon = trimmed.split_once(':')?.1;
            if after_colon.contains("failed")
                || after_colon.contains("timed out")
                || after_colon.contains("leaked")
                || after_colon.contains("aborted")
            {
                return None;
            }
            let mut p = None;
            let mut s = 0u64;
            for part in after_colon.split(',') {
                if let Some(v) = parse_count_before(part, "passed") {
                    p = Some(v);
                } else if let Some(v) = parse_count_before(part, "skipped") {
                    s = v;
                }
            }
            summary = Some((p?, s));
            continue;
        }
        if trimmed.starts_with("PASS [") || trimmed.starts_with("PASS ") {
            saw_pass = true;
            continue;
        }
        if trimmed.starts_with("SKIP [")
            || trimmed.starts_with("Starting ")
            || trimmed.chars().all(|c| c == '-')
            || is_cargo_build_line(trimmed)
        {
            continue;
        }
        return None;
    }

    let (passed, skipped) = summary?;
    if saw_pass && passed > 0 && last_non_empty.starts_with("Summary [") {
        Some(TestPassReceipt {
            runner: "cargo nextest",
            passed,
            skipped,
        })
    } else {
        None
    }
}

fn detect_pytest(lines: &[Cow<'_, str>]) -> Option<TestPassReceipt> {
    let mut saw_start = false;
    let mut summary: Option<(u64, u64)> = None;
    let mut last_idx = 0usize;
    let mut summary_idx = 0usize;

    for (idx, raw) in lines.iter().enumerate() {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        last_idx = idx;
        let inner = trimmed.trim_matches('=').trim();
        if inner == "test session starts" && trimmed.starts_with('=') && trimmed.ends_with('=') {
            saw_start = true;
            continue;
        }
        if !saw_start {
            return None;
        }
        if trimmed.starts_with('=') && trimmed.ends_with('=') && inner.contains(" passed") {
            if inner.contains("failed")
                || inner.contains("error")
                || inner.contains("warning")
                || inner.contains("xpassed")
            {
                return None;
            }
            let counts_part = inner.split(" in ").next()?;
            let mut p = None;
            let mut s = 0u64;
            for part in counts_part.split(',') {
                if let Some(v) = parse_count_before(part, "passed") {
                    p = Some(v);
                } else if let Some(v) = parse_count_before(part, "skipped") {
                    s = s.saturating_add(v);
                } else {
                    let v = parse_count_before(part, "xfailed")?;
                    s = s.saturating_add(v);
                }
            }
            summary = Some((p?, s));
            summary_idx = idx;
        }
    }

    let (passed, skipped) = summary?;
    if saw_start && passed > 0 && summary_idx == last_idx {
        Some(TestPassReceipt {
            runner: "pytest",
            passed,
            skipped,
        })
    } else {
        None
    }
}

fn detect_jest_or_vitest(lines: &[Cow<'_, str>]) -> Option<TestPassReceipt> {
    let mut runner = None;
    let mut passed = None;
    let mut skipped = 0u64;
    let mut saw_suites_or_files = false;
    let mut last_summary_idx = 0usize;
    let mut last_non_empty_idx = 0usize;

    for (idx, raw) in lines.iter().enumerate() {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        last_non_empty_idx = idx;
        if trimmed.starts_with("Test Suites:") {
            if trimmed.contains("failed") {
                return None;
            }
            saw_suites_or_files = true;
            runner = Some("jest");
            last_summary_idx = idx;
        } else if trimmed.starts_with("Test Files") {
            if trimmed.contains("failed") {
                return None;
            }
            saw_suites_or_files = true;
            runner = Some("vitest");
            last_summary_idx = idx;
        } else if let Some(rest) = trimmed.strip_prefix("Tests:") {
            if rest.contains("failed") || rest.contains("todo") {
                return None;
            }
            for part in rest.split(',') {
                if let Some(v) = parse_count_before(part, "passed") {
                    passed = Some(v);
                } else if let Some(v) = parse_count_before(part, "skipped") {
                    skipped = v;
                }
            }
            last_summary_idx = idx;
        } else if let Some(rest) = trimmed.strip_prefix("Tests  ") {
            if rest.contains("failed") || rest.contains("todo") {
                return None;
            }
            let before_paren = rest.split('(').next().unwrap_or(rest);
            for part in before_paren.split('|') {
                if let Some(v) = parse_count_before(part, "passed") {
                    passed = Some(v);
                } else if let Some(v) = parse_count_before(part, "skipped") {
                    skipped = v;
                }
            }
            last_summary_idx = idx;
        } else if saw_suites_or_files
            && (trimmed.starts_with("Snapshots:")
                || trimmed.starts_with("Time:")
                || trimmed.starts_with("Ran all test suites")
                || trimmed.starts_with("Start at")
                || trimmed.starts_with("Duration"))
        {
            last_summary_idx = idx;
        }
    }

    let runner = runner?;
    let passed = passed?;
    if saw_suites_or_files && passed > 0 && last_summary_idx == last_non_empty_idx {
        Some(TestPassReceipt {
            runner,
            passed,
            skipped,
        })
    } else {
        None
    }
}

fn detect_go_test(lines: &[Cow<'_, str>]) -> Option<TestPassReceipt> {
    let mut individual_passed = 0u64;
    let mut skipped = 0u64;
    let mut ok_packages = 0u64;
    let mut last_non_empty = "";

    for raw in lines {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        last_non_empty = trimmed;
        if trimmed.starts_with("--- PASS:") {
            individual_passed += 1;
            continue;
        }
        if trimmed.starts_with("--- SKIP:") {
            skipped += 1;
            continue;
        }
        if trimmed.starts_with("ok\t") || trimmed.starts_with("ok  \t") {
            ok_packages += 1;
            continue;
        }
        if trimmed == "PASS"
            || trimmed.starts_with("=== RUN")
            || trimmed.starts_with("=== PAUSE")
            || trimmed.starts_with("=== CONT")
            || trimmed.starts_with("?\t")
            || trimmed.starts_with("?   \t")
        {
            continue;
        }
        return None;
    }

    let passed = if individual_passed > 0 {
        individual_passed
    } else {
        ok_packages
    };
    let clean_tail = last_non_empty == "PASS"
        || last_non_empty.starts_with("ok\t")
        || last_non_empty.starts_with("ok  \t")
        || last_non_empty.starts_with("?\t")
        || last_non_empty.starts_with("?   \t");
    if passed > 0 && clean_tail {
        Some(TestPassReceipt {
            runner: "go test",
            passed,
            skipped,
        })
    } else {
        None
    }
}

pub(super) fn is_failing_test_output(body: &str, exit_code: Option<i64>, is_error: bool) -> bool {
    let failed_exit = is_error || exit_code.is_some_and(|code| code != 0);
    let looks_like_runner = body.contains("test result:")
        || (body.contains("running ") && body.contains(" test"))
        || body.contains("Summary [")
        || body.contains("test session starts")
        || body.contains("=== FAILURES ===")
        || body.contains("Test Suites:")
        || body.contains("Test Files")
        || body.contains("--- FAIL:")
        || body.contains("FAIL\t");
    if !looks_like_runner {
        return false;
    }
    failed_exit
        || body.contains("FAILED")
        || body.contains("--- FAIL:")
        || body.contains("FAIL\t")
        || body.contains("FAIL [")
        || body.contains("panicked at")
        || body.contains("AssertionError")
}

fn is_failure_signal_line(line: &str) -> bool {
    let trimmed = line.trim();
    (trimmed.starts_with("---- ") && trimmed.ends_with(" stdout ----"))
        || trimmed == "failures:"
        || trimmed.starts_with("test result:")
        || trimmed.contains("... FAILED")
        || trimmed.contains("panicked at")
        || (trimmed.starts_with("thread '") && trimmed.contains("panicked"))
        || (trimmed.starts_with("assertion ") && trimmed.contains("failed"))
        || trimmed.starts_with("left:")
        || trimmed.starts_with("right:")
        || trimmed.starts_with("error[")
        || trimmed.starts_with("error:")
        || trimmed.starts_with("FAIL [")
        || trimmed.starts_with("TIMEOUT [")
        || trimmed.starts_with("Summary [")
        || trimmed.starts_with("--- STDOUT:")
        || trimmed.starts_with("--- STDERR:")
        || trimmed.contains("=== FAILURES ===")
        || trimmed.contains("=== ERRORS ===")
        || trimmed.contains("=== short test summary info ===")
        || trimmed.starts_with("FAILED ")
        || trimmed.starts_with("ERROR ")
        || trimmed.starts_with("E   ")
        || trimmed.starts_with("____")
        || trimmed.contains("AssertionError")
        || trimmed.starts_with("FAIL ")
        || trimmed.starts_with("● ")
        || trimmed.starts_with("× ")
        || trimmed.starts_with("Expected:")
        || trimmed.starts_with("Received:")
        || trimmed.starts_with("Test Suites:")
        || trimmed.starts_with("Test Files")
        || trimmed.starts_with("Tests:")
        || trimmed.starts_with("--- FAIL:")
        || trimmed.starts_with("FAIL\t")
        || trimmed.starts_with("panic:")
}

fn is_passing_noise_line(line: &str) -> bool {
    let trimmed = line.trim();
    (trimmed.starts_with("test ") && trimmed.ends_with("... ok"))
        || trimmed.starts_with("PASS [")
        || trimmed.starts_with("--- PASS:")
        || trimmed.starts_with("=== RUN")
        || trimmed.ends_with(" PASSED")
        || trimmed.contains(" PASSED [")
        || trimmed.starts_with("✓ ")
        || trimmed.starts_with("Compiling ")
}

pub(super) fn prioritize_test_failures(text: &str, cap: usize, guidance: &str) -> Option<String> {
    let raw_lines: Vec<&str> = text.lines().collect();
    if raw_lines.is_empty() {
        return None;
    }
    let clean: Vec<Cow<'_, str>> = raw_lines.iter().map(|line| strip_ansi(line)).collect();
    let mut keep = vec![false; raw_lines.len()];
    let mut found_signal = false;

    for (idx, line) in clean.iter().enumerate() {
        if is_failure_signal_line(line) {
            found_signal = true;
            let start = idx.saturating_sub(2);
            let max_end = (idx + 35).min(raw_lines.len());
            for pos in start..max_end {
                if pos > idx && is_passing_noise_line(&clean[pos]) {
                    break;
                }
                keep[pos] = true;
            }
        }
    }
    if !found_signal {
        return None;
    }

    let tail_start = raw_lines.len().saturating_sub(20);
    for flag in &mut keep[tail_start..] {
        *flag = true;
    }

    let worst_footer = format!(
        "\n[Test failure output prioritized for model context: {} bytes omitted from {} captured bytes. Full captured output remains available. Recover with {guidance}.]\n",
        text.len(),
        text.len()
    );
    if cap <= worst_footer.len() + 64 {
        return None;
    }
    let budget = cap - worst_footer.len();

    let mut assembled = String::with_capacity(budget.min(text.len()));
    let mut omitted_lines = 0usize;
    let mut kept_bytes = 0usize;
    for (idx, line) in raw_lines.iter().enumerate() {
        if !keep[idx] {
            omitted_lines += 1;
            continue;
        }
        if omitted_lines > 0 {
            let note = format!("[... {omitted_lines} passing/log lines omitted ...]\n");
            if assembled.len() + note.len() <= budget {
                assembled.push_str(&note);
            }
            omitted_lines = 0;
        }
        let needed = line.len() + 1;
        if assembled.len() + needed <= budget {
            assembled.push_str(line);
            assembled.push('\n');
            kept_bytes += needed;
        } else {
            let tail_text = raw_lines[tail_start..].join("\n");
            let tail_budget = (budget / 3).min(tail_text.len());
            let mut tail_slice_start = tail_text.len().saturating_sub(tail_budget);
            while tail_slice_start < tail_text.len()
                && !tail_text.is_char_boundary(tail_slice_start)
            {
                tail_slice_start += 1;
            }
            let head_limit = budget.saturating_sub(tail_text.len() - tail_slice_start + 32);
            let mut cut = assembled.len().min(head_limit);
            while cut > 0 && !assembled.is_char_boundary(cut) {
                cut -= 1;
            }
            assembled.truncate(cut);
            assembled.push_str("\n[... middle failures truncated ...]\n");
            assembled.push_str(&tail_text[tail_slice_start..]);
            assembled.push('\n');
            break;
        }
    }

    let omitted_bytes = text.len().saturating_sub(kept_bytes.min(text.len()));
    let footer = format!(
        "\n[Test failure output prioritized for model context: {omitted_bytes} bytes omitted from {} captured bytes. Full captured output remains available. Recover with {guidance}.]\n",
        text.len()
    );
    let mut result = assembled;
    result.push_str(&footer);
    (result.len() <= cap).then_some(result)
}
