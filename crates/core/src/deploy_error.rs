//! Format deploy/build failures for storage and the dashboard API.
//! Raw tool output stays available as a capped build log; the headline stays short.

const BUILD_LOG_MARKER: &str = "\n--- build log ---\n";
const MAX_BUILD_LOG_CHARS: usize = 48_000;
const MAX_SUMMARY_CHARS: usize = 280;

/// Persistable failure text: short summary + optional capped log (delimiter format).
pub fn format_for_storage(raw: &str) -> String {
    let cleaned = strip_node_stacks(raw);
    let summary = summarize(&cleaned);
    let log = cap_chars(cleaned.trim(), MAX_BUILD_LOG_CHARS);

    if log.is_empty() || log == summary {
        return summary;
    }
    // Avoid duplicating a one-line failure into a twin panel.
    if log.lines().count() <= 1 && log.len() <= MAX_SUMMARY_CHARS {
        return summary;
    }
    format!("{summary}{BUILD_LOG_MARKER}{log}")
}

/// Split stored `error_message` into (summary, optional build log).
pub fn split_stored(stored: &str) -> (String, Option<String>) {
    if let Some((head, log)) = stored.split_once(BUILD_LOG_MARKER) {
        let summary = head.trim();
        let log = log.trim();
        if summary.is_empty() {
            return (summarize(log), Some(cap_chars(log, MAX_BUILD_LOG_CHARS)));
        }
        if log.is_empty() {
            return (summary.to_string(), None);
        }
        return (summary.to_string(), Some(log.to_string()));
    }
    // Legacy: whole dump in error_message — derive a headline, keep rest as log.
    let cleaned = strip_node_stacks(stored);
    let summary = summarize(&cleaned);
    let log = cleaned.trim();
    if log.is_empty() {
        return (summary, None);
    }
    if log.lines().count() <= 1 && log.len() <= MAX_SUMMARY_CHARS {
        return (summary, None);
    }
    (summary, Some(cap_chars(log, MAX_BUILD_LOG_CHARS)))
}

fn summarize(raw: &str) -> String {
    let lines: Vec<&str> = raw
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();

    // Prefer concrete tool errors over wrapper lines like
    // "lacho-js build failed: Error: Build failed with 1 error:" or
    // "npm run build failed in …".
    let pick = lines
        .iter()
        .find(|l| {
            let t = **l;
            t.contains("Could not resolve")
                || t.contains("Module not found")
                || t.contains(": ERROR:")
                || t.starts_with("ERROR:")
                || t.starts_with("ERROR ")
        })
        .or_else(|| {
            lines.iter().find(|l| {
                let u = l.to_ascii_uppercase();
                u == "BUILD FAILED" || u.ends_with(" BUILD FAILED")
            })
        })
        .or_else(|| {
            lines.iter().find(|l| {
                let t = **l;
                let lower = t.to_ascii_lowercase();
                (t.starts_with("Error:") || t.starts_with("error:"))
                    && !lower.contains("build failed with")
            })
        })
        .or_else(|| lines.first())
        .copied()
        .unwrap_or("Deploy failed");

    // Drop noisy prefixes when we found a better inner error line.
    let pick = pick
        .trim_start_matches("lacho-js build failed:")
        .trim_start_matches("Error:")
        .trim_start_matches("error:")
        .trim();

    let summary = if pick.chars().count() > MAX_SUMMARY_CHARS {
        let truncated: String = pick.chars().take(MAX_SUMMARY_CHARS).collect();
        format!("{truncated}…")
    } else {
        pick.to_string()
    };

    if summary.is_empty() {
        "Deploy failed".into()
    } else {
        summary
    }
}

/// Drop Node/`esbuild` stack frames — they dominate the UI and rarely help app authors.
fn strip_node_stacks(raw: &str) -> String {
    let mut out = Vec::new();
    let mut skipping_stack = false;
    for line in raw.lines() {
        let trimmed = line.trim_start();
        let is_at_frame = trimmed.starts_with("at ")
            || trimmed.starts_with("at Object.")
            || trimmed.starts_with("at Module.")
            || trimmed.starts_with("at async ");

        if is_at_frame {
            skipping_stack = true;
            continue;
        }
        if skipping_stack {
            // Keep skipping the Error object dump that follows the stack.
            if trimmed.is_empty()
                || trimmed.starts_with('}')
                || trimmed.starts_with('{')
                || trimmed.starts_with("errors:")
                || trimmed.starts_with("warnings:")
                || trimmed.contains("[Getter/Setter]")
                || trimmed.starts_with("code:")
                || trimmed.starts_with("pluginName:")
            {
                continue;
            }
            skipping_stack = false;
        }
        out.push(line);
    }
    out.join("\n")
}

fn cap_chars(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    // Prefer keeping the end (where esbuild/npm usually put the real error).
    let start = s.len().saturating_sub(max);
    // Align to a char boundary.
    let start = s[start..]
        .char_indices()
        .next()
        .map(|(i, _)| start + i)
        .unwrap_or(start);
    format!("…(truncated)\n{}", &s[start..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summarizes_esbuild_resolve_error() {
        let raw = r#"lacho-js build failed: Error: Build failed with 1 error:
../../checkout/apps/dashboard/.output/server/node_modules/@better-auth/core/dist/instrumentation/attributes.mjs:1:113: ERROR: Could not resolve "@opentelemetry/semantic-conventions"
    at failureErrorWithLog (/Users/x/esbuild/lib/main.js:1467:15)
    at /Users/x/esbuild/lib/main.js:926:25
    at Socket.emit (node:events:509:28) {
  errors: [Getter/Setter],
  warnings: [Getter/Setter]
}
"#;
        let stored = format_for_storage(raw);
        let (summary, log) = split_stored(&stored);
        assert!(
            summary.contains("Could not resolve \"@opentelemetry/semantic-conventions\""),
            "summary={summary}"
        );
        assert!(
            !summary.contains("at failureErrorWithLog"),
            "summary={summary}"
        );
        let log = log.expect("log");
        assert!(!log.contains("at failureErrorWithLog"));
        assert!(log.contains("Could not resolve"));
    }

    #[test]
    fn legacy_plain_text_splits() {
        let raw = "npm run build failed in /tmp/x (exit exit status: 1):\nline1\nERROR: boom\nline3\nline4\nline5";
        let (summary, log) = split_stored(raw);
        assert!(summary.contains("ERROR: boom") || summary.contains("boom"));
        assert!(log.is_some());
    }
}
