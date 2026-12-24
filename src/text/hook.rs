//! In-memory `RTXTTHK1` text hook dictionary for zero-latency text replacement.

use std::collections::HashMap;

pub const TEXT_HOOK_MAGIC: &[u8; 8] = b"RTXTTHK1";
pub const TEXT_HOOK_VERSION: u32 = 1;
pub const TEXT_HOOK_FLAG_FONT_PRIORITY: u32 = 1 << 0;

pub(crate) const MAX_TEXT_HOOK_BYTES: usize = 64 * 1024 * 1024;
const MAX_SECTION_ENTRIES: usize = 2_000_000;
const MAX_STRING_BYTES: usize = 1_048_576;

/// Engine-agnostic zero-latency text hook dictionary (`RTXTTHK1`) loaded into the core.
#[derive(Clone, Debug, Default)]
pub struct TextHook {
    active: bool,
    font_priority: bool,
    speakers: HashMap<String, String>,
    by_id: HashMap<String, String>,
    by_text: HashMap<String, String>,
}

impl TextHook {
    pub fn parse(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() < 28 || bytes.len() > MAX_TEXT_HOOK_BYTES {
            return Err(format!(
                "RTXTTHK1 payload size {} is out of bounds",
                bytes.len()
            ));
        }
        if &bytes[..8] != TEXT_HOOK_MAGIC {
            return Err("RTXTTHK1 has invalid magic".to_string());
        }
        let version = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        if version != TEXT_HOOK_VERSION {
            return Err(format!("RTXTTHK1 unsupported version {version}"));
        }
        let flags = u32::from_le_bytes(bytes[12..16].try_into().unwrap());
        let font_priority = (flags & TEXT_HOOK_FLAG_FONT_PRIORITY) != 0;

        let mut pos = 16usize;
        let speakers = read_section(bytes, &mut pos, "speakers")?;
        let by_id = read_section(bytes, &mut pos, "by_id")?;
        let by_text = read_section(bytes, &mut pos, "by_text")?;
        if pos != bytes.len() {
            return Err(format!(
                "RTXTTHK1 has {} trailing bytes",
                bytes.len() - pos
            ));
        }

        let active = !speakers.is_empty() || !by_id.is_empty() || !by_text.is_empty();
        Ok(Self {
            active,
            font_priority,
            speakers,
            by_id,
            by_text,
        })
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn font_priority(&self) -> bool {
        self.font_priority
    }

    pub fn resolve_text(&self, text: &str) -> Option<String> {
        if !self.active {
            return None;
        }
        if let Some(mapped) = self.by_text.get(text) {
            return Some(mapped.clone());
        }
        if let Some(mapped) = self.speakers.get(text) {
            return Some(mapped.clone());
        }
        let (prefix, trimmed, suffix) = split_outer_whitespace(text);
        if let Some(inner) = strip_speaker_brackets(trimmed)
            && let Some(mapped) = self.speakers.get(inner)
        {
            return Some(format!("{prefix}\u{3010}{mapped}\u{3011}{suffix}"));
        }
        if !trimmed.is_empty() && trimmed != text {
            if let Some(mapped) = self.by_text.get(trimmed) {
                return Some(format!("{prefix}{mapped}{suffix}"));
            }
            if let Some(mapped) = self.speakers.get(trimmed) {
                return Some(format!("{prefix}{mapped}{suffix}"));
            }
        }
        None
    }

    pub fn resolve_speaker(&self, name: &str) -> Option<String> {
        if !self.active {
            return None;
        }
        if let Some(mapped) = self.speakers.get(name) {
            return Some(mapped.clone());
        }
        if let Some(mapped) = self.by_text.get(name) {
            return Some(mapped.clone());
        }
        let (prefix, trimmed, suffix) = split_outer_whitespace(name);
        if let Some(inner) = strip_speaker_brackets(trimmed)
            && let Some(mapped) = self.speakers.get(inner)
        {
            return Some(format!("{prefix}\u{3010}{mapped}\u{3011}{suffix}"));
        }
        if !trimmed.is_empty() && trimmed != name {
            if let Some(mapped) = self.speakers.get(trimmed) {
                return Some(format!("{prefix}{mapped}{suffix}"));
            }
            if let Some(mapped) = self.by_text.get(trimmed) {
                return Some(format!("{prefix}{mapped}{suffix}"));
            }
        }
        None
    }

    /// Resolves by script source location (`by_id`) before falling back to [`Self::resolve_text`].
    ///
    /// When `script` is provided, only script-qualified `script\0line` keys are matched so
    /// flat-dictionary sequential IDs (`"1"`, `"2"`, ...) cannot collide with script line indices.
    /// When `script` is `None`, bare `line` keys in `by_id` are checked.
    pub fn resolve_with_source(
        &self,
        script: Option<&str>,
        line: Option<usize>,
        text: &str,
    ) -> Option<String> {
        if !self.active {
            return None;
        }
        if !self.by_id.is_empty()
            && let Some(line) = line
        {
            match script {
                Some(script) => {
                    let key = format!("{script}\0{line}");
                    if let Some(mapped) = self.by_id.get(&key) {
                        return Some(mapped.clone());
                    }
                    if script.contains('\\') {
                        let normalized = format!("{}\0{line}", script.replace('\\', "/"));
                        if let Some(mapped) = self.by_id.get(&normalized) {
                            return Some(mapped.clone());
                        }
                    }
                }
                None => {
                    if let Some(mapped) = self.by_id.get(&line.to_string()) {
                        return Some(mapped.clone());
                    }
                }
            }
        }
        self.resolve_text(text)
    }
}

fn split_outer_whitespace(text: &str) -> (&str, &str, &str) {
    let trimmed_start = text.trim_start();
    let prefix_len = text.len() - trimmed_start.len();
    let trimmed = trimmed_start.trim_end();
    let suffix_start = prefix_len + trimmed.len();
    (&text[..prefix_len], trimmed, &text[suffix_start..])
}

fn strip_speaker_brackets(text: &str) -> Option<&str> {
    text.strip_prefix('\u{3010}')
        .and_then(|rest| rest.strip_suffix('\u{3011}'))
}

fn read_section(
    bytes: &[u8],
    pos: &mut usize,
    label: &str,
) -> Result<HashMap<String, String>, String> {
    if *pos + 4 > bytes.len() {
        return Err(format!("RTXTTHK1 truncated reading {label} count"));
    }
    let count = u32::from_le_bytes(bytes[*pos..*pos + 4].try_into().unwrap()) as usize;
    *pos += 4;
    if count > MAX_SECTION_ENTRIES {
        return Err(format!(
            "RTXTTHK1 {label} entry count {count} exceeds limit"
        ));
    }
    let max_possible = (bytes.len() - *pos) / 8;
    let mut map = HashMap::with_capacity(count.min(max_possible));
    for index in 0..count {
        let key = read_utf8_string(bytes, pos, label, index)?;
        let value = read_utf8_string(bytes, pos, label, index)?;
        map.insert(key, value);
    }
    Ok(map)
}

fn read_utf8_string(
    bytes: &[u8],
    pos: &mut usize,
    label: &str,
    index: usize,
) -> Result<String, String> {
    if *pos + 4 > bytes.len() {
        return Err(format!(
            "RTXTTHK1 truncated reading {label}[{index}] length"
        ));
    }
    let len = u32::from_le_bytes(bytes[*pos..*pos + 4].try_into().unwrap()) as usize;
    *pos += 4;
    if len > MAX_STRING_BYTES {
        return Err(format!(
            "RTXTTHK1 {label}[{index}] exceeds string byte limit"
        ));
    }
    let end = pos
        .checked_add(len)
        .ok_or_else(|| format!("RTXTTHK1 offset overflow in {label}[{index}]"))?;
    if end > bytes.len() {
        return Err(format!(
            "RTXTTHK1 {label}[{index}] extends past payload end"
        ));
    }
    let text = std::str::from_utf8(&bytes[*pos..end])
        .map_err(|err| format!("RTXTTHK1 {label}[{index}] is invalid UTF-8: {err}"))?;
    *pos = end;
    Ok(text.to_owned())
}

#[cfg(test)]
pub(crate) fn encode_text_hook(
    font_priority: bool,
    speakers: &[(&str, &str)],
    by_id: &[(&str, &str)],
    by_text: &[(&str, &str)],
) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(TEXT_HOOK_MAGIC);
    out.extend_from_slice(&TEXT_HOOK_VERSION.to_le_bytes());
    let flags = if font_priority {
        TEXT_HOOK_FLAG_FONT_PRIORITY
    } else {
        0
    };
    out.extend_from_slice(&flags.to_le_bytes());
    for section in [speakers, by_id, by_text] {
        out.extend_from_slice(&(section.len() as u32).to_le_bytes());
        for &(key, val) in section {
            out.extend_from_slice(&(key.len() as u32).to_le_bytes());
            out.extend_from_slice(key.as_bytes());
            out.extend_from_slice(&(val.len() as u32).to_le_bytes());
            out.extend_from_slice(val.as_bytes());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_resolves_text_speaker_and_source_entries() {
        let payload = encode_text_hook(
            true,
            &[("Alice", "\u{7231}\u{4E3D}\u{4E1D}"), ("Shared", "SpeakerForm")],
            &[
                ("script/ch01.ast\012", "Line 12 override"),
                ("7", "Bare line 7"),
            ],
            &[
                ("hello", "\u{4F60}\u{597D}"),
                ("Shared", "DialogueForm"),
            ],
        );
        let hook = TextHook::parse(&payload).expect("valid RTXTTHK1");
        assert!(hook.is_active());
        assert!(hook.font_priority());

        assert_eq!(hook.resolve_text("hello").as_deref(), Some("\u{4F60}\u{597D}"));
        assert_eq!(hook.resolve_text("Shared").as_deref(), Some("DialogueForm"));
        assert_eq!(hook.resolve_speaker("Shared").as_deref(), Some("SpeakerForm"));
        assert_eq!(
            hook.resolve_text("\u{3010}Alice\u{3011}").as_deref(),
            Some("\u{3010}\u{7231}\u{4E3D}\u{4E1D}\u{3011}")
        );
        assert_eq!(
            hook.resolve_text("  hello\n").as_deref(),
            Some("  \u{4F60}\u{597D}\n")
        );
        assert_eq!(
            hook.resolve_speaker(" \u{3010}Alice\u{3011} ").as_deref(),
            Some(" \u{3010}\u{7231}\u{4E3D}\u{4E1D}\u{3011} ")
        );
        assert_eq!(hook.resolve_text("   "), None);
        assert_eq!(hook.resolve_text("untouched"), None);

        assert_eq!(
            hook.resolve_with_source(Some("script/ch01.ast"), Some(12), "hello")
                .as_deref(),
            Some("Line 12 override")
        );
        assert_eq!(
            hook.resolve_with_source(Some("script\\ch01.ast"), Some(12), "hello")
                .as_deref(),
            Some("Line 12 override")
        );
        // Script-qualified lookups must not collide with bare sequential IDs.
        assert_eq!(
            hook.resolve_with_source(Some("script/ch01.ast"), Some(7), "hello")
                .as_deref(),
            Some("\u{4F60}\u{597D}")
        );
        assert_eq!(
            hook.resolve_with_source(None, Some(7), "untouched").as_deref(),
            Some("Bare line 7")
        );
    }

    #[test]
    fn rejects_invalid_rtxtthk1_payloads() {
        assert!(TextHook::parse(b"BADMAGIC").is_err());

        let mut wrong_version = encode_text_hook(true, &[], &[], &[]);
        wrong_version[8..12].copy_from_slice(&2u32.to_le_bytes());
        assert!(TextHook::parse(&wrong_version).is_err());

        let mut trailing = encode_text_hook(false, &[], &[], &[]);
        trailing.push(0);
        assert!(TextHook::parse(&trailing).is_err());

        let mut invalid_utf8 = encode_text_hook(false, &[("a", "b")], &[], &[]);
        let last = invalid_utf8.len() - 1;
        invalid_utf8[last] = 0xFF;
        assert!(TextHook::parse(&invalid_utf8).is_err());

        let mut truncated = encode_text_hook(false, &[("a", "b")], &[], &[]);
        truncated.pop();
        assert!(TextHook::parse(&truncated).is_err());

        let empty = encode_text_hook(false, &[], &[], &[]);
        let parsed = TextHook::parse(&empty).expect("empty valid table");
        assert!(!parsed.is_active());
        assert!(!parsed.font_priority());
    }
}
