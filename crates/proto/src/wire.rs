//! Schema-free protobuf wire-format parser. Independent of the schema decoder so it can
//! reject malformed input with a byte offset and never allocate past its limits.

use std::fmt::{self, Write};

#[derive(Debug, Clone, Copy)]
pub struct WireLimits {
    pub max_message_bytes: usize,
    pub max_depth: usize,
    pub max_fields: usize,
    /// Longest length-delimited payload that is also tried as a nested message.
    pub max_nested_bytes: usize,
}

pub const DEFAULT_LIMITS: WireLimits = WireLimits {
    max_message_bytes: 8 * 1024 * 1024,
    max_depth: 16,
    max_fields: 10_000,
    max_nested_bytes: 64 * 1024,
};

const MAX_VARINT_BYTES: usize = 10;
const MAX_FIELD_NUMBER: u64 = 536_870_911;

#[derive(Debug, Clone, PartialEq)]
pub enum WireValue {
    Varint(u64),
    Fixed64(u64),
    Fixed32(u32),
    Bytes {
        data: Vec<u8>,
        utf8: Option<String>,
        nested: Option<Vec<WireField>>,
    },
    Group(Vec<WireField>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct WireField {
    pub number: u32,
    pub wire_type: u8,
    pub offset: usize,
    pub value: WireValue,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Parsed {
    pub fields: Vec<WireField>,
    /// Set when a limit stopped the walk before the end of the input.
    pub truncated: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireError {
    pub message: String,
    pub offset: usize,
}

impl fmt::Display for WireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} at byte {}", self.message, self.offset)
    }
}

impl std::error::Error for WireError {}

fn err<T>(message: impl Into<String>, offset: usize) -> Result<T, WireError> {
    Err(WireError {
        message: message.into(),
        offset,
    })
}

pub fn wire_type_name(wire_type: u8) -> &'static str {
    match wire_type {
        0 => "varint",
        1 => "fixed64",
        2 => "len",
        3 => "group",
        4 => "end-group",
        5 => "fixed32",
        _ => "unknown",
    }
}

struct Cursor<'a> {
    bytes: &'a [u8],
    pos: usize,
    /// Offset of `bytes[0]` in the outermost message, for error positions.
    base: usize,
}

impl Cursor<'_> {
    fn at(&self) -> usize {
        self.base + self.pos
    }

    fn varint(&mut self) -> Result<u64, WireError> {
        let start = self.at();
        let mut value = 0u64;
        for i in 0..MAX_VARINT_BYTES {
            let Some(&byte) = self.bytes.get(self.pos) else {
                return err("Truncated varint", start);
            };
            self.pos += 1;
            if i == MAX_VARINT_BYTES - 1 && byte > 1 {
                return err("Varint exceeds 64 bits", start);
            }
            value |= u64::from(byte & 0x7f) << (7 * i);
            if byte & 0x80 == 0 {
                return Ok(value);
            }
        }
        err("Varint longer than 10 bytes", start)
    }

    fn take(&mut self, n: usize, what: &str) -> Result<&[u8], WireError> {
        let start = self.at();
        if self.bytes.len() - self.pos < n {
            return err(format!("{what} runs past the end of the message"), start);
        }
        let slice = &self.bytes[self.pos..self.pos + n];
        self.pos += n;
        Ok(slice)
    }
}

pub fn parse(bytes: &[u8], limits: &WireLimits) -> Result<Parsed, WireError> {
    if bytes.len() > limits.max_message_bytes {
        return err(
            format!(
                "Message of {} bytes exceeds limit of {}",
                bytes.len(),
                limits.max_message_bytes
            ),
            0,
        );
    }
    let mut cursor = Cursor {
        bytes,
        pos: 0,
        base: 0,
    };
    let (fields, truncated) = parse_level(&mut cursor, limits, 0, None)?;
    Ok(Parsed { fields, truncated })
}

fn parse_level(
    c: &mut Cursor,
    limits: &WireLimits,
    depth: usize,
    group: Option<u32>,
) -> Result<(Vec<WireField>, Option<String>), WireError> {
    if depth > limits.max_depth {
        return err(
            format!("Nesting deeper than {} levels", limits.max_depth),
            c.at(),
        );
    }
    let mut fields = Vec::new();
    while c.pos < c.bytes.len() {
        if fields.len() >= limits.max_fields {
            return Ok((
                fields,
                Some(format!("Field limit of {} reached", limits.max_fields)),
            ));
        }
        let offset = c.at();
        let tag = c.varint()?;
        if tag > u64::from(u32::MAX) {
            return err("Field tag exceeds 32 bits", offset);
        }
        let number = tag >> 3;
        let wire_type = (tag & 7) as u8;
        if number == 0 {
            return err("Invalid field number 0", offset);
        }
        if number > MAX_FIELD_NUMBER {
            return err(format!("Field number {number} exceeds 2^29-1"), offset);
        }
        let number = number as u32;
        let value = match wire_type {
            0 => WireValue::Varint(c.varint()?),
            1 => {
                let raw = c.take(8, "fixed64")?;
                WireValue::Fixed64(u64::from_le_bytes(raw.try_into().expect("8 bytes")))
            }
            5 => {
                let raw = c.take(4, "fixed32")?;
                WireValue::Fixed32(u32::from_le_bytes(raw.try_into().expect("4 bytes")))
            }
            2 => {
                let len_at = c.at();
                let len = c.varint()?;
                if len > (c.bytes.len() - c.pos) as u64 {
                    return err(
                        format!("Length {len} runs past the end of the message"),
                        len_at,
                    );
                }
                let base = c.at();
                let data = c.take(len as usize, "length-delimited field")?.to_vec();
                let nested = if !data.is_empty() && data.len() <= limits.max_nested_bytes {
                    let mut child = Cursor {
                        bytes: &data,
                        pos: 0,
                        base,
                    };
                    match parse_level(&mut child, limits, depth + 1, None) {
                        Ok((fields, None)) => Some(fields),
                        _ => None,
                    }
                } else {
                    None
                };
                let utf8 = std::str::from_utf8(&data).ok().map(str::to_owned);
                WireValue::Bytes { data, utf8, nested }
            }
            3 => {
                let (inner, truncated) = parse_level(c, limits, depth + 1, Some(number))?;
                if truncated.is_some() {
                    return Ok((fields, truncated));
                }
                WireValue::Group(inner)
            }
            4 => {
                return match group {
                    Some(open) if open == number => Ok((fields, None)),
                    Some(open) => err(
                        format!("End-group {number} does not match open group {open}"),
                        offset,
                    ),
                    None => err(format!("Unexpected end-group for field {number}"), offset),
                };
            }
            other => return err(format!("Unsupported wire type {other}"), offset),
        };
        fields.push(WireField {
            number,
            wire_type,
            offset,
            value,
        });
    }
    if let Some(open) = group {
        return err(format!("Unterminated group for field {open}"), c.at());
    }
    Ok((fields, None))
}

/// Cheap check: the bytes parse as one protobuf message, ignoring nested guesses.
pub fn parses_as_message(bytes: &[u8]) -> bool {
    let limits = WireLimits {
        max_message_bytes: 16 * 1024 * 1024,
        max_depth: 2,
        max_fields: usize::MAX,
        max_nested_bytes: 0,
    };
    parse(bytes, &limits).is_ok()
}

/// Top-level varint fields only, for auto-decode rules.
pub fn top_level_varints(bytes: &[u8]) -> Option<Vec<(u32, u64)>> {
    let limits = WireLimits {
        max_nested_bytes: 0,
        ..DEFAULT_LIMITS
    };
    let parsed = parse(bytes, &limits).ok()?;
    Some(
        parsed
            .fields
            .into_iter()
            .filter_map(|f| match f.value {
                WireValue::Varint(v) => Some((f.number, v)),
                _ => None,
            })
            .collect(),
    )
}

const PREVIEW_BYTES: usize = 48;

/// Indented, human-readable field tree.
pub fn render(parsed: &Parsed) -> String {
    let mut out = String::new();
    render_level(&mut out, &parsed.fields, 0);
    if let Some(reason) = &parsed.truncated {
        let _ = writeln!(out, "… stopped early: {reason}");
    }
    out
}

fn render_level(out: &mut String, fields: &[WireField], depth: usize) {
    let pad = "  ".repeat(depth);
    for f in fields {
        let head = format!("{pad}#{} {}", f.number, wire_type_name(f.wire_type));
        match &f.value {
            WireValue::Varint(v) => {
                let signed = *v as i64;
                let zigzag = ((*v >> 1) as i64) ^ -((*v & 1) as i64);
                let _ = write!(out, "{head}: {v}");
                if signed < 0 {
                    let _ = write!(out, "  int64 {signed}");
                }
                if zigzag != signed {
                    let _ = write!(out, "  sint {zigzag}");
                }
                out.push('\n');
            }
            WireValue::Fixed64(v) => {
                let _ = writeln!(
                    out,
                    "{head}: 0x{v:016x}  double {}  int64 {}",
                    f64::from_bits(*v),
                    *v as i64
                );
            }
            WireValue::Fixed32(v) => {
                let _ = writeln!(
                    out,
                    "{head}: 0x{v:08x}  float {}  int32 {}",
                    f32::from_bits(*v),
                    *v as i32
                );
            }
            WireValue::Bytes { data, utf8, nested } => {
                let _ = write!(out, "{head}({})", data.len());
                if let Some(inner) = nested {
                    out.push_str(" message?");
                    if let Some(text) = utf8.as_deref().filter(|t| printable(t)) {
                        let _ = write!(out, "  or string {}", quote(text));
                    }
                    out.push('\n');
                    render_level(out, inner, depth + 1);
                } else if let Some(text) = utf8 {
                    let _ = writeln!(out, ": {}", quote(text));
                } else {
                    let _ = writeln!(out, ": {}", hex_preview(data));
                }
            }
            WireValue::Group(inner) => {
                let _ = writeln!(out, "{head}");
                render_level(out, inner, depth + 1);
            }
        }
    }
}

fn printable(text: &str) -> bool {
    !text.is_empty()
        && text
            .chars()
            .all(|c| !c.is_control() || c == '\n' || c == '\t')
}

fn quote(text: &str) -> String {
    let shown: String = text.chars().take(200).collect();
    let mut q = format!("{shown:?}");
    if shown.len() < text.len() {
        q.push('…');
    }
    q
}

fn hex_preview(data: &[u8]) -> String {
    let mut s: Vec<String> = data
        .iter()
        .take(PREVIEW_BYTES)
        .map(|b| format!("{b:02x}"))
        .collect();
    if data.len() > PREVIEW_BYTES {
        s.push("…".into());
    }
    s.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn parses_scalars_and_nested() {
        // 1: 150, 2: "hi", 3: {1: 1}, 4: fixed32 1.0f
        let bytes = hex("089601120268691a0208012d0000803f");
        let parsed = parse(&bytes, &DEFAULT_LIMITS).unwrap();
        assert_eq!(parsed.fields.len(), 4);
        assert_eq!(parsed.fields[0].value, WireValue::Varint(150));
        match &parsed.fields[1].value {
            WireValue::Bytes { utf8, .. } => assert_eq!(utf8.as_deref(), Some("hi")),
            other => panic!("{other:?}"),
        }
        match &parsed.fields[2].value {
            WireValue::Bytes {
                nested: Some(n), ..
            } => {
                assert_eq!(n[0].value, WireValue::Varint(1))
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(parsed.fields[3].value, WireValue::Fixed32(0x3f80_0000));
        let text = render(&parsed);
        assert!(text.contains("#1 varint: 150"), "{text}");
        assert!(text.contains("float 1"), "{text}");
    }

    #[test]
    fn rejects_malformed_input_with_offset() {
        let cases: &[(&str, &str, usize)] = &[
            ("08", "Truncated varint", 1),
            ("00", "Invalid field number 0", 0),
            ("0a05ff", "Length 5 runs past", 1),
            ("0e", "Unsupported wire type 6", 0),
            ("0c", "Unexpected end-group", 0),
            ("0b0801", "Unterminated group", 3),
            ("08ffffffffffffffffffff01", "Varint", 1),
        ];
        for (input, message, offset) in cases {
            let e = parse(&hex(input), &DEFAULT_LIMITS).unwrap_err();
            assert!(e.message.starts_with(message), "{input}: {e}");
            assert_eq!(e.offset, *offset, "{input}: {e}");
        }
    }

    #[test]
    fn groups_and_limits() {
        let parsed = parse(&hex("0b08010c"), &DEFAULT_LIMITS).unwrap();
        assert!(matches!(parsed.fields[0].value, WireValue::Group(ref g) if g.len() == 1));
        let limited = WireLimits {
            max_fields: 1,
            ..DEFAULT_LIMITS
        };
        let parsed = parse(&hex("08011002"), &limited).unwrap();
        assert_eq!(parsed.fields.len(), 1);
        assert!(parsed.truncated.is_some());
    }
}
