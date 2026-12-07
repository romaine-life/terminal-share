//! What a home PC posts, the record kept for it, and the share's id.

use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::Value;

const MAX_COLS: i64 = 1000;
const MAX_ROWS: i64 = 500;
const MAX_TITLE_CHARS: usize = 256;
const MAX_FAMILY_CHARS: usize = 64;
const PALETTE_SIZE: usize = 16;

/// The snapshot terminal's colors: palette is ANSI 0-15 in order.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Theme {
    pub foreground: String,
    pub background: String,
    pub cursor: String,
    pub palette: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Font {
    pub family: String,
}

/// What a home PC posts: a cols x rows terminal and the VT stream that draws it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Snapshot {
    pub cols: i64,
    pub rows: i64,
    pub vt: String,
    pub title: String,
    pub theme: Theme,
    pub font: Font,
}

/// A stored snapshot: GET /api/snapshots/<id> answers with it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Record {
    pub id: String,
    pub created_at: String,
    pub expires_at: String,
    pub device: String,
    #[serde(flatten)]
    pub snapshot: Snapshot,
}

/// What each field must be, for the sentence a wrongly typed one gets.
fn kind(field: &str) -> &'static str {
    match field {
        "cols" | "rows" => "a whole number",
        "vt" | "title" | "font.family" => "a string",
        "theme" | "font" => "an object",
        "theme.foreground" | "theme.background" | "theme.cursor" => "a #RRGGBB color",
        "theme.palette" => "a list of 16 #RRGGBB colors",
        _ => "",
    }
}

fn wrong_type(field: &str) -> String {
    format!("{field} must be {}.", kind(field))
}

/// A field read as the Go service's typed decode read it: absent and null are None, a value
/// of the wrong type is its sentence.
fn int(o: &serde_json::Map<String, Value>, field: &str) -> Result<Option<i64>, String> {
    match o.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n.as_i64().map(Some).ok_or_else(|| wrong_type(field)),
        Some(_) => Err(wrong_type(field)),
    }
}

fn string(
    o: &serde_json::Map<String, Value>,
    key: &str,
    field: &str,
) -> Result<Option<String>, String> {
    match o.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(wrong_type(field)),
    }
}

fn object<'a>(
    o: &'a serde_json::Map<String, Value>,
    field: &str,
) -> Result<Option<&'a serde_json::Map<String, Value>>, String> {
    match o.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(m)) => Ok(Some(m)),
        Some(_) => Err(wrong_type(field)),
    }
}

fn is_hex_color(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 7 && b[0] == b'#' && b[1..].iter().all(u8::is_ascii_hexdigit)
}

/// A font family is drawn into CSS and canvas font strings, so it is one family name with
/// no quotes, commas or semicolons.
fn is_font_family(s: &str) -> bool {
    let mut chars = s.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && chars.all(|c| c.is_ascii_alphanumeric() || " ._+()-".contains(c))
}

/// Reads and checks a posted body. Its error is one sentence for the caller.
pub fn parse(body: &[u8]) -> Result<Snapshot, String> {
    let mut values = serde_json::Deserializer::from_slice(body).into_iter::<Value>();
    let value = match values.next() {
        Some(Ok(v)) => v,
        _ => return Err("The body is not valid JSON.".to_string()),
    };
    let empty = serde_json::Map::new();
    let o = match &value {
        Value::Object(o) => o,
        Value::Null => &empty,
        _ => return Err("The body must be a JSON object.".to_string()),
    };

    // Each field's type first, as the typed decode fails before anything is checked.
    let cols = int(o, "cols")?;
    let rows = int(o, "rows")?;
    let vt = string(o, "vt", "vt")?;
    let title = string(o, "title", "title")?;
    let theme = object(o, "theme")?;
    let (mut foreground, mut background, mut cursor, mut palette) = (None, None, None, None);
    if let Some(t) = theme {
        foreground = string(t, "foreground", "theme.foreground")?;
        background = string(t, "background", "theme.background")?;
        cursor = string(t, "cursor", "theme.cursor")?;
        palette = match t.get("palette") {
            None | Some(Value::Null) => None,
            Some(Value::Array(items)) => Some(
                items
                    .iter()
                    .map(|c| c.as_str().map(str::to_string))
                    .collect::<Option<Vec<String>>>()
                    .ok_or_else(|| wrong_type("theme.palette"))?,
            ),
            Some(_) => return Err(wrong_type("theme.palette")),
        };
    }
    let font = object(o, "font")?;
    let family = match font {
        Some(f) => string(f, "family", "font.family")?,
        None => None,
    };
    if values.next().is_some() {
        return Err("The body must be a single JSON object.".to_string());
    }

    let cols = cols.ok_or("cols is required.")?;
    if !(1..=MAX_COLS).contains(&cols) {
        return Err(format!("cols must be from 1 to {MAX_COLS}."));
    }
    let rows = rows.ok_or("rows is required.")?;
    if !(1..=MAX_ROWS).contains(&rows) {
        return Err(format!("rows must be from 1 to {MAX_ROWS}."));
    }
    let vt = vt
        .filter(|vt| !vt.is_empty())
        .ok_or("vt is required: the VT stream that draws the screen.")?;
    if title
        .as_ref()
        .is_some_and(|t| t.chars().count() > MAX_TITLE_CHARS)
    {
        return Err(format!(
            "title must be at most {MAX_TITLE_CHARS} characters."
        ));
    }
    if theme.is_none() {
        return Err("theme is required.".to_string());
    }
    let family = family
        .map(|f| f.trim().to_string())
        .filter(|f| !f.is_empty())
        .ok_or("font.family is required.")?;
    if family.chars().count() > MAX_FAMILY_CHARS || !is_font_family(&family) {
        return Err(format!(
            "font.family must be one font family name of at most {MAX_FAMILY_CHARS} letters, digits, spaces and . _ + ( ) -."
        ));
    }
    let mut colors = Vec::new();
    for (name, value) in [
        ("theme.foreground", foreground),
        ("theme.background", background),
        ("theme.cursor", cursor),
    ] {
        match value {
            Some(c) if is_hex_color(&c) => colors.push(c),
            _ => return Err(format!("{name} must be a #RRGGBB color.")),
        }
    }
    let palette = palette.filter(|p| p.len() == PALETTE_SIZE).ok_or_else(|| {
        format!("theme.palette must hold exactly {PALETTE_SIZE} colors, ANSI 0 to 15.")
    })?;
    if let Some(i) = palette.iter().position(|c| !is_hex_color(c)) {
        return Err(format!("theme.palette[{i}] must be a #RRGGBB color."));
    }
    let [foreground, background, cursor]: [String; 3] = colors.try_into().unwrap();
    Ok(Snapshot {
        cols,
        rows,
        vt,
        title: title.unwrap_or_default(),
        theme: Theme {
            foreground,
            background,
            cursor,
            palette,
        },
        font: Font { family },
    })
}

/// 128 random bits as lowercase base32 without padding: 26 characters.
pub fn new_id() -> String {
    let mut b = [0u8; 16];
    rand::rngs::OsRng.fill_bytes(&mut b);
    base32(&b)
}

/// RFC 4648 base32, lowercase, without padding.
fn base32(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";
    let mut out = String::new();
    let (mut buffer, mut bits) = (0u32, 0u32);
    for &b in bytes {
        buffer = (buffer << 8) | u32::from(b);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(ALPHABET[((buffer >> bits) & 31) as usize] as char);
        }
    }
    if bits > 0 {
        out.push(ALPHABET[((buffer << (5 - bits)) & 31) as usize] as char);
    }
    out
}

/// Whether `id` could be a share's id.
pub fn valid_id(id: &str) -> bool {
    id.len() == 26
        && id
            .bytes()
            .all(|c| c.is_ascii_lowercase() || (b'2'..=b'7').contains(&c))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base32_matches_rfc4648() {
        // RFC 4648's test vectors, lowercased and unpadded.
        for (input, want) in [
            ("", ""),
            ("f", "my"),
            ("fo", "mzxq"),
            ("foo", "mzxw6"),
            ("foob", "mzxw6yq"),
            ("fooba", "mzxw6ytb"),
            ("foobar", "mzxw6ytboi"),
        ] {
            assert_eq!(base32(input.as_bytes()), want, "{input}");
        }
    }
}
