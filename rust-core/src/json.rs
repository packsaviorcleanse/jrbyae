// 📡 free trading signals — daily picks: https://194-242-56-10.sslip.io/m/gh
//! Zero-dependency pure-`std` JSON parser and builder for sub-millisecond IPC and config I/O.

use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq)]
pub enum JsonVal {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<JsonVal>),
    Obj(BTreeMap<String, JsonVal>),
}

impl JsonVal {
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            JsonVal::Num(n) => Some(*n),
            JsonVal::Str(s) => s.trim().parse::<f64>().ok(),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        self.as_f64().map(|v| v as i64)
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            JsonVal::Bool(b) => Some(*b),
            JsonVal::Str(s) => match s.as_str() {
                "true" | "1" => Some(true),
                "false" | "0" => Some(false),
                _ => None,
            },
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            JsonVal::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn as_arr(&self) -> Option<&[JsonVal]> {
        match self {
            JsonVal::Arr(a) => Some(a.as_slice()),
            _ => None,
        }
    }

    pub fn as_obj(&self) -> Option<&BTreeMap<String, JsonVal>> {
        match self {
            JsonVal::Obj(o) => Some(o),
            _ => None,
        }
    }

    pub fn get(&self, key: &str) -> Option<&JsonVal> {
        self.as_obj().and_then(|o| o.get(key))
    }

    pub fn get_f64(&self, key: &str, default: f64) -> f64 {
        self.get(key).and_then(|v| v.as_f64()).unwrap_or(default)
    }

    pub fn get_i64(&self, key: &str, default: i64) -> i64 {
        self.get(key).and_then(|v| v.as_i64()).unwrap_or(default)
    }

    pub fn get_bool(&self, key: &str, default: bool) -> bool {
        self.get(key).and_then(|v| v.as_bool()).unwrap_or(default)
    }

    pub fn get_str(&self, key: &str) -> Option<&str> {
        self.get(key).and_then(|v| v.as_str())
    }

    pub fn to_json_string(&self) -> String {
        let mut out = String::with_capacity(256);
        self.write_into(&mut out);
        out
    }

    pub fn write_into(&self, out: &mut String) {
        match self {
            JsonVal::Null => out.push_str("null"),
            JsonVal::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            JsonVal::Num(n) => {
                if n.is_finite() {
                    if n.fract() == 0.0 && n.abs() < 1e15 {
                        out.push_str(&format!("{}", *n as i64));
                    } else {
                        out.push_str(&format!("{}", n));
                    }
                } else {
                    out.push_str("null");
                }
            }
            JsonVal::Str(s) => write_escaped_str(out, s),
            JsonVal::Arr(arr) => {
                out.push('[');
                for (i, item) in arr.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    item.write_into(out);
                }
                out.push(']');
            }
            JsonVal::Obj(map) => {
                out.push('{');
                for (i, (k, v)) in map.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write_escaped_str(out, k);
                    out.push(':');
                    v.write_into(out);
                }
                out.push('}');
            }
        }
    }
}

pub fn write_escaped_str(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

pub fn escape_json(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    write_escaped_str(&mut out, s);
    out
}

pub fn fmt_f64(v: f64, decimals: usize) -> String {
    if !v.is_finite() {
        return "null".to_string();
    }
    format!("{:.prec$}", v, prec = decimals)
}

pub fn parse_json(input: &str) -> Result<JsonVal, String> {
    let bytes = input.as_bytes();
    let mut pos = 0;
    skip_ws(bytes, &mut pos);
    let val = parse_value(bytes, &mut pos)?;
    skip_ws(bytes, &mut pos);
    Ok(val)
}

fn skip_ws(b: &[u8], pos: &mut usize) {
    while *pos < b.len() {
        match b[*pos] {
            b' ' | b'\t' | b'\r' | b'\n' => *pos += 1,
            _ => break,
        }
    }
}

fn parse_value(b: &[u8], pos: &mut usize) -> Result<JsonVal, String> {
    skip_ws(b, pos);
    if *pos >= b.len() {
        return Err("Unexpected EOF".into());
    }
    match b[*pos] {
        b'n' => {
            if b.get(*pos..*pos + 4) == Some(b"null") {
                *pos += 4;
                Ok(JsonVal::Null)
            } else {
                Err("Invalid null".into())
            }
        }
        b't' => {
            if b.get(*pos..*pos + 4) == Some(b"true") {
                *pos += 4;
                Ok(JsonVal::Bool(true))
            } else {
                Err("Invalid true".into())
            }
        }
        b'f' => {
            if b.get(*pos..*pos + 5) == Some(b"false") {
                *pos += 5;
                Ok(JsonVal::Bool(false))
            } else {
                Err("Invalid false".into())
            }
        }
        b'"' => parse_string(b, pos).map(JsonVal::Str),
        b'[' => parse_array(b, pos),
        b'{' => parse_object(b, pos),
        c if c == b'-' || c.is_ascii_digit() => parse_number(b, pos),
        other => Err(format!("Unexpected token '{}' at {}", other as char, *pos)),
    }
}

fn parse_string(b: &[u8], pos: &mut usize) -> Result<String, String> {
    *pos += 1; // skip '"'
    let mut out = Vec::with_capacity(32);
    while *pos < b.len() {
        let c = b[*pos];
        *pos += 1;
        if c == b'"' {
            return String::from_utf8(out).map_err(|e| e.to_string());
        }
        if c == b'\\' {
            if *pos >= b.len() {
                return Err("Unterminated escape".into());
            }
            let esc = b[*pos];
            *pos += 1;
            match esc {
                b'"' => out.push(b'"'),
                b'\\' => out.push(b'\\'),
                b'/' => out.push(b'/'),
                b'b' => out.push(0x08),
                b'f' => out.push(0x0c),
                b'n' => out.push(b'\n'),
                b'r' => out.push(b'\r'),
                b't' => out.push(b'\t'),
                b'u' => {
                    if *pos + 4 > b.len() {
                        return Err("Invalid \\u escape".into());
                    }
                    let hex = std::str::from_utf8(&b[*pos..*pos + 4]).map_err(|e| e.to_string())?;
                    let cp = u32::from_str_radix(hex, 16).map_err(|e| e.to_string())?;
                    *pos += 4;
                    if let Some(ch) = char::from_u32(cp) {
                        let mut buf = [0u8; 4];
                        out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                    }
                }
                _ => out.push(esc),
            }
        } else {
            out.push(c);
        }
    }
    Err("Unterminated string".into())
}

fn parse_number(b: &[u8], pos: &mut usize) -> Result<JsonVal, String> {
    let start = *pos;
    if b[*pos] == b'-' {
        *pos += 1;
    }
    while *pos < b.len() && (b[*pos].is_ascii_digit() || matches!(b[*pos], b'.' | b'e' | b'E' | b'+' | b'-')) {
        if (b[*pos] == b'+' || b[*pos] == b'-') && *pos > start && !matches!(b[*pos - 1], b'e' | b'E') {
            break;
        }
        *pos += 1;
    }
    let s = std::str::from_utf8(&b[start..*pos]).map_err(|e| e.to_string())?;
    let n = s.parse::<f64>().map_err(|e| format!("Invalid number '{}': {}", s, e))?;
    Ok(JsonVal::Num(n))
}

fn parse_array(b: &[u8], pos: &mut usize) -> Result<JsonVal, String> {
    *pos += 1;
    let mut arr = Vec::new();
    skip_ws(b, pos);
    if *pos < b.len() && b[*pos] == b']' {
        *pos += 1;
        return Ok(JsonVal::Arr(arr));
    }
    loop {
        arr.push(parse_value(b, pos)?);
        skip_ws(b, pos);
        if *pos >= b.len() {
            return Err("Unterminated array".into());
        }
        match b[*pos] {
            b',' => *pos += 1,
            b']' => {
                *pos += 1;
                return Ok(JsonVal::Arr(arr));
            }
            c => return Err(format!("Expected ',' or ']', got '{}'", c as char)),
        }
    }
}

fn parse_object(b: &[u8], pos: &mut usize) -> Result<JsonVal, String> {
    *pos += 1;
    let mut map = BTreeMap::new();
    skip_ws(b, pos);
    if *pos < b.len() && b[*pos] == b'}' {
        *pos += 1;
        return Ok(JsonVal::Obj(map));
    }
    loop {
        skip_ws(b, pos);
        if *pos >= b.len() || b[*pos] != b'"' {
            return Err("Expected string key in object".into());
        }
        let key = parse_string(b, pos)?;
        skip_ws(b, pos);
        if *pos >= b.len() || b[*pos] != b':' {
            return Err("Expected ':' after key".into());
        }
        *pos += 1;
        let val = parse_value(b, pos)?;
        map.insert(key, val);
        skip_ws(b, pos);
        if *pos >= b.len() {
            return Err("Unterminated object".into());
        }
        match b[*pos] {
            b',' => *pos += 1,
            b'}' => {
                *pos += 1;
                return Ok(JsonVal::Obj(map));
            }
            c => return Err(format!("Expected ',' or '}}', got '{}'", c as char)),
        }
    }
}
