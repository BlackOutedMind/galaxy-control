//! Asks phones for a faster Bluetooth link.
//!
//! Android lets a link pause for 30 to 50 ms between exchanges unless the
//! keyboard or mouse asks for less, which makes the pointer stutter. On Linux
//! only the Bluetooth service's settings, owned by root, can ask.

use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, ensure};

const SETTINGS: &str = "/etc/bluetooth/main.conf";

/// Intervals of 11.25 to 15 ms, in steps of 1.25 ms. Android rounds anything
/// lower up, to protect sound. The timeout, in steps of 10 ms, survives a weak
/// moment that the default of 420 ms does not.
const WANTED: [(&str, &str); 4] = [
    ("MinConnectionInterval", "9"),
    ("MaxConnectionInterval", "12"),
    ("ConnectionLatency", "0"),
    ("ConnectionSupervisionTimeout", "300"),
];

/// The key a line sets, if any.
fn key(line: &str) -> Option<&str> {
    let line = line.trim();
    if line.starts_with('#') {
        return None;
    }
    line.split_once('=').map(|(key, _)| key.trim())
}

/// Puts the wanted values in the `[LE]` section and leaves the rest alone.
fn adjusted(text: &str) -> String {
    let wanted = || WANTED.iter().map(|(key, value)| format!("{key}={value}"));
    let mut lines: Vec<String> = Vec::new();
    let (mut inside, mut done) = (false, false);
    for line in text.lines() {
        if line.trim_start().starts_with('[') {
            inside = line.trim() == "[LE]";
            lines.push(line.to_string());
            if inside && !done {
                lines.extend(wanted());
                done = true;
            }
        } else if !(inside && key(line).is_some_and(|key| WANTED.iter().any(|(wanted, _)| *wanted == key))) {
            lines.push(line.to_string());
        }
    }
    if !done {
        lines.extend([String::new(), "[LE]".to_string()]);
        lines.extend(wanted());
    }
    lines.join("\n") + "\n"
}

/// Whether some shorter interval was asked for already.
pub fn is_fast() -> bool {
    let text = std::fs::read_to_string(SETTINGS).unwrap_or_default();
    let value = |line: &str| line.split_once('=').and_then(|(_, value)| value.trim().parse::<u32>().ok());
    text.lines().any(|line| key(line) == Some("MaxConnectionInterval") && value(line).is_some_and(|v| v <= 16))
}

/// Changes the settings and restarts the Bluetooth service. Needs root.
pub fn setup() -> Result<()> {
    let file = Path::new(SETTINGS);
    let text = match std::fs::read_to_string(file) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error).context(format!("read {SETTINGS}")),
    };
    let new = adjusted(&text);
    if new == text {
        println!("{SETTINGS} already asks for a fast link.");
        return Ok(());
    }
    let backup = file.with_extension("conf.before-galaxy-control");
    if !text.is_empty() && !backup.exists() {
        std::fs::write(&backup, &text).context("save a copy of the settings; run this with sudo")?;
        println!("Saved the old settings as {}.", backup.display());
    }
    std::fs::write(file, new).with_context(|| format!("change {SETTINGS}; run this with sudo"))?;
    let status = Command::new("systemctl").args(["restart", "bluetooth"]).status();
    ensure!(status.is_ok_and(|s| s.success()), "changed {SETTINGS}, but restart the Bluetooth service yourself");
    println!("Done. Bluetooth restarted, so devices reconnect now.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adds_the_section_once() {
        let new = adjusted("[General]\nName=x\n");
        assert!(new.starts_with("[General]\nName=x\n\n[LE]\nMinConnectionInterval=9\n"));
        assert_eq!(adjusted(&new), new);
    }

    #[test]
    fn replaces_only_its_own_values() {
        let old = "[LE]\n# about\n#MinConnectionInterval=\nMinConnectionInterval=40\nScanWindowConnect=3\n[GATT]\nCache=yes\n";
        let new = adjusted(old);
        assert!(!new.contains("=40") && new.contains("#MinConnectionInterval=\n"));
        assert!(new.ends_with("ScanWindowConnect=3\n[GATT]\nCache=yes\n"));
        assert_eq!(new.matches("[LE]").count(), 1);
    }
}
