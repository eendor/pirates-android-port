//! Minimal JSON reader for the update manifest. No external crates.
//! Handles objects, arrays, strings (with escapes), numbers, bools and null.

#[derive(Clone, Debug, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

impl Json {
    pub fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Obj(items) => items.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
    pub fn as_str(&self) -> Option<&str> {
        match self { Json::Str(s) => Some(s), _ => None }
    }
    pub fn as_f64(&self) -> Option<f64> {
        match self { Json::Num(n) => Some(*n), _ => None }
    }
    pub fn as_u64(&self) -> Option<u64> {
        match self { Json::Num(n) if *n >= 0.0 => Some(*n as u64), _ => None }
    }
    pub fn as_array(&self) -> Option<&[Json]> {
        match self { Json::Arr(a) => Some(a), _ => None }
    }
}

pub fn parse(input: &str) -> Result<Json, String> {
    let mut p = Parser { b: input.as_bytes(), i: 0 };
    let value = p.value()?;
    p.ws();
    if p.i != p.b.len() {
        return Err(format!("trailing JSON data at byte {}", p.i));
    }
    Ok(value)
}

struct Parser<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> Parser<'a> {
    fn ws(&mut self) {
        while self.i < self.b.len() && matches!(self.b[self.i], b' ' | b'\n' | b'\r' | b'\t') {
            self.i += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }

    fn value(&mut self) -> Result<Json, String> {
        self.ws();
        match self.peek() {
            Some(b'{') => self.object(),
            Some(b'[') => self.array(),
            Some(b'"') => Ok(Json::Str(self.string()?)),
            Some(b't') => { self.literal(b"true")?; Ok(Json::Bool(true)) }
            Some(b'f') => { self.literal(b"false")?; Ok(Json::Bool(false)) }
            Some(b'n') => { self.literal(b"null")?; Ok(Json::Null) }
            Some(b'-') | Some(b'0'..=b'9') => self.number(),
            other => Err(format!("unexpected JSON byte {other:?} at {}", self.i)),
        }
    }

    fn literal(&mut self, word: &[u8]) -> Result<(), String> {
        if self.b.get(self.i..self.i + word.len()) == Some(word) {
            self.i += word.len();
            Ok(())
        } else {
            Err(format!("bad JSON literal at {}", self.i))
        }
    }

    fn number(&mut self) -> Result<Json, String> {
        let start = self.i;
        while let Some(c) = self.peek() {
            if matches!(c, b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E') {
                self.i += 1;
            } else {
                break;
            }
        }
        let s = std::str::from_utf8(&self.b[start..self.i]).map_err(|e| e.to_string())?;
        s.parse::<f64>().map(Json::Num).map_err(|e| format!("bad number {s}: {e}"))
    }

    fn object(&mut self) -> Result<Json, String> {
        self.i += 1; // {
        let mut out = Vec::new();
        loop {
            self.ws();
            if self.peek() == Some(b'}') { self.i += 1; break; }
            if self.peek() != Some(b'"') { return Err(format!("expected object key at {}", self.i)); }
            let key = self.string()?;
            self.ws();
            if self.peek() != Some(b':') { return Err(format!("expected ':' at {}", self.i)); }
            self.i += 1;
            let value = self.value()?;
            out.push((key, value));
            self.ws();
            match self.peek() {
                Some(b',') => self.i += 1,
                Some(b'}') => { self.i += 1; break; }
                _ => return Err(format!("expected ',' or '}}' at {}", self.i)),
            }
        }
        Ok(Json::Obj(out))
    }

    fn array(&mut self) -> Result<Json, String> {
        self.i += 1; // [
        let mut out = Vec::new();
        loop {
            self.ws();
            if self.peek() == Some(b']') { self.i += 1; break; }
            out.push(self.value()?);
            self.ws();
            match self.peek() {
                Some(b',') => self.i += 1,
                Some(b']') => { self.i += 1; break; }
                _ => return Err(format!("expected ',' or ']' at {}", self.i)),
            }
        }
        Ok(Json::Arr(out))
    }

    fn string(&mut self) -> Result<String, String> {
        self.i += 1; // opening quote
        let mut out = String::new();
        while self.i < self.b.len() {
            let c = self.b[self.i];
            self.i += 1;
            match c {
                b'"' => return Ok(out),
                b'\\' => {
                    let esc = *self.b.get(self.i).ok_or("truncated JSON escape")?;
                    self.i += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let hi = self.hex4()?;
                            let code = if (0xD800..=0xDBFF).contains(&hi)
                                && self.b.get(self.i..self.i + 2) == Some(b"\\u")
                            {
                                self.i += 2;
                                let lo = self.hex4()?;
                                0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00)
                            } else {
                                hi
                            };
                            out.push(char::from_u32(code).unwrap_or('\u{fffd}'));
                        }
                        _ => return Err(format!("bad JSON escape \\{}", esc as char)),
                    }
                }
                0..=31 => return Err(format!("control byte in JSON string at {}", self.i - 1)),
                _ => {
                    // UTF-8: collect the continuation bytes belonging to this char.
                    let len = utf8_len(c);
                    let end = (self.i - 1 + len).min(self.b.len());
                    let s = std::str::from_utf8(&self.b[self.i - 1..end]).map_err(|e| e.to_string())?;
                    out.push_str(s);
                    self.i = end;
                }
            }
        }
        Err("unterminated JSON string".into())
    }

    fn hex4(&mut self) -> Result<u32, String> {
        if self.i + 4 > self.b.len() { return Err("truncated \\u escape".into()); }
        let mut v = 0u32;
        for _ in 0..4 {
            let c = self.b[self.i];
            self.i += 1;
            let d = match c {
                b'0'..=b'9' => (c - b'0') as u32,
                b'a'..=b'f' => (c - b'a' + 10) as u32,
                b'A'..=b'F' => (c - b'A' + 10) as u32,
                _ => return Err("bad hex digit in \\u escape".into()),
            };
            v = v * 16 + d;
        }
        Ok(v)
    }
}

fn utf8_len(first: u8) -> usize {
    match first {
        0..=0x7f => 1,
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf7 => 4,
        _ => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_manifest_shape() {
        let s = r#"{"schema":1,"version":"1.0.0","files":[{"path":"Assets/Pak0.FPK","size":42,"sha256":"abc"}],"mirrors":["https://a/b.zip"]}"#;
        let j = parse(s).unwrap();
        assert_eq!(j.get("version").unwrap().as_str(), Some("1.0.0"));
        assert_eq!(j.get("schema").unwrap().as_u64(), Some(1));
        let files = j.get("files").unwrap().as_array().unwrap();
        assert_eq!(files[0].get("path").unwrap().as_str(), Some("Assets/Pak0.FPK"));
        assert_eq!(files[0].get("size").unwrap().as_u64(), Some(42));
    }

    #[test]
    fn handles_escapes_and_numbers() {
        let j = parse(r#"{"s":"a\tb\u00e9","n":-1.25e2}"#).unwrap();
        assert_eq!(j.get("s").unwrap().as_str(), Some("a\tb\u{e9}"));
        assert_eq!(j.get("n").unwrap().as_f64(), Some(-125.0));
    }
}
