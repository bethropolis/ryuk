pub const BYTES_PER_MIB: u64 = 1_048_576;

pub fn format_seconds(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3_600 {
        format!("{}m {}s", secs / 60, secs % 60)
    } else {
        format!("{}h {}m", secs / 3_600, (secs % 3_600) / 60)
    }
}

/// Shortens a label to `max_len` characters without splitting a character.
pub fn truncate(text: &str, max_len: usize) -> String {
    if text.chars().count() <= max_len {
        return text.to_string();
    }
    let kept = text
        .chars()
        .take(max_len.saturating_sub(1))
        .collect::<String>();
    format!("{kept}…")
}

pub fn mib(bytes: u64) -> f64 {
    bytes as f64 / BYTES_PER_MIB as f64
}
