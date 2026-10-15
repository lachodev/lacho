use anyhow::{bail, Context, Result};

/// Parse Elasticsearch-style byte sizes: `256kb`, `4mb`, `1gb` (binary units).
pub fn parse_byte_size(input: &str) -> Result<u64> {
    let s = input.trim();
    if s.is_empty() {
        bail!("empty byte size");
    }
    let lower = s.to_ascii_lowercase();
    let (num, unit) = if lower.ends_with("gb") {
        (&lower[..lower.len() - 2], "gb")
    } else if lower.ends_with("mb") {
        (&lower[..lower.len() - 2], "mb")
    } else if lower.ends_with("kb") {
        (&lower[..lower.len() - 2], "kb")
    } else if lower.ends_with('b') {
        (&lower[..lower.len() - 1], "b")
    } else {
        bail!("byte size must end with b, kb, mb, or gb (e.g. 4mb): {input}");
    };
    let value: f64 = num
        .trim()
        .parse()
        .with_context(|| format!("invalid byte size number in {input:?}"))?;
    if value < 0.0 {
        bail!("byte size must be non-negative: {input}");
    }
    let mult = match unit {
        "b" => 1_u64,
        "kb" => 1024,
        "mb" => 1024 * 1024,
        "gb" => 1024 * 1024 * 1024,
        _ => unreachable!(),
    };
    Ok((value * mult as f64).round() as u64)
}

/// Parse Elasticsearch-style durations into milliseconds: `500ms`, `15s`, `5m`, `1h`.
pub fn parse_duration_ms(input: &str) -> Result<u64> {
    let s = input.trim();
    if s.is_empty() {
        bail!("empty duration");
    }
    let lower = s.to_ascii_lowercase();
    let (num, unit) = if lower.ends_with("ms") {
        (&lower[..lower.len() - 2], "ms")
    } else if lower.ends_with('s') {
        (&lower[..lower.len() - 1], "s")
    } else if lower.ends_with('m') {
        (&lower[..lower.len() - 1], "m")
    } else if lower.ends_with('h') {
        (&lower[..lower.len() - 1], "h")
    } else {
        bail!("duration must end with ms, s, m, or h (e.g. 15s): {input}");
    };
    let value: f64 = num
        .trim()
        .parse()
        .with_context(|| format!("invalid duration number in {input:?}"))?;
    if value < 0.0 {
        bail!("duration must be non-negative: {input}");
    }
    let ms = match unit {
        "ms" => value,
        "s" => value * 1_000.0,
        "m" => value * 60_000.0,
        "h" => value * 3_600_000.0,
        _ => unreachable!(),
    };
    Ok(ms.round() as u64)
}

pub fn format_byte_size(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    const GB: u64 = MB * 1024;
    if bytes >= GB && bytes.is_multiple_of(GB) {
        format!("{}gb", bytes / GB)
    } else if bytes >= MB && bytes.is_multiple_of(MB) {
        format!("{}mb", bytes / MB)
    } else if bytes >= KB && bytes.is_multiple_of(KB) {
        format!("{}kb", bytes / KB)
    } else {
        format!("{bytes}b")
    }
}

pub fn format_duration_ms(ms: u64) -> String {
    if ms >= 3_600_000 && ms.is_multiple_of(3_600_000) {
        format!("{}h", ms / 3_600_000)
    } else if ms >= 60_000 && ms.is_multiple_of(60_000) {
        format!("{}m", ms / 60_000)
    } else if ms >= 1_000 && ms.is_multiple_of(1_000) {
        format!("{}s", ms / 1_000)
    } else {
        format!("{ms}ms")
    }
}
