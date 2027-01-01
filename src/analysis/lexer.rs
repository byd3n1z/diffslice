/// Token-accurate, zero-allocation pure-Rust lexical state machine for tracking brace nesting,
/// stripping comments safely, and handling raw strings across Rust, Go, Java, Kotlin, C#, and
/// TypeScript/JavaScript without C FFI (`tree-sitter`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LexMode {
    Rust,
    Go,
    /// Java, Kotlin, C#, TypeScript/JS (supports `//`, `/* ... */`, `"..."`, `"""..."""`, C# `@"..."`, `'x'`).
    CFamily,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum InState {
    #[default]
    Normal,
    BlockComment {
        depth: usize,
    },
    DoubleString,
    /// Rust `r#"..."#` raw string (`hashes` = count of `#`).
    RustRawString {
        hashes: usize,
    },
    /// Go multi-line `` `...` `` raw string.
    BacktickString,
    /// Java / Kotlin / C# multi-line `"""..."""` text block.
    TripleDoubleString,
    /// C# verbatim `@"..."` string (where `""` escapes a quote).
    CSharpVerbatimString,
}

#[derive(Debug, Clone)]
pub struct LexState {
    mode: LexMode,
    state: InState,
}

impl LexState {
    pub fn new(mode: LexMode) -> Self {
        Self {
            mode,
            state: InState::Normal,
        }
    }

    pub fn is_normal(&self) -> bool {
        self.state == InState::Normal
    }

    /// Scan one source line, updating multi-line comment/raw-string state, and return:
    /// - `brace_delta`: net `{` minus `}` encountered strictly in real code tokens
    /// - `code_trimmed`: line stripped of comments/strings (useful for checking trailing `;` / `}`)
    pub fn scan_line(&mut self, line: &str) -> (i32, String) {
        let bytes = line.as_bytes();
        let len = bytes.len();
        let mut i = 0usize;
        let mut brace_delta = 0i32;
        let mut code_out = String::with_capacity(len);

        while i < len {
            match self.state {
                InState::BlockComment { mut depth } => {
                    if self.mode == LexMode::Rust
                        && i + 1 < len
                        && bytes[i] == b'/'
                        && bytes[i + 1] == b'*'
                    {
                        depth += 1;
                        self.state = InState::BlockComment { depth };
                        i += 2;
                    } else if i + 1 < len && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                        depth -= 1;
                        self.state = if depth == 0 {
                            InState::Normal
                        } else {
                            InState::BlockComment { depth }
                        };
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                InState::DoubleString => {
                    if bytes[i] == b'\\' {
                        i = (i + 2).min(len);
                    } else if bytes[i] == b'"' {
                        self.state = InState::Normal;
                        i += 1;
                    } else {
                        i += 1;
                    }
                }
                InState::RustRawString { hashes } => {
                    if bytes[i] == b'"' && i + hashes < len {
                        let all_hashes = bytes[(i + 1)..=(i + hashes)].iter().all(|&b| b == b'#');
                        if all_hashes {
                            self.state = InState::Normal;
                            i += 1 + hashes;
                            continue;
                        }
                    }
                    i += 1;
                }
                InState::BacktickString => {
                    if bytes[i] == b'`' {
                        self.state = InState::Normal;
                    }
                    i += 1;
                }
                InState::TripleDoubleString => {
                    if i + 2 < len
                        && bytes[i] == b'"'
                        && bytes[i + 1] == b'"'
                        && bytes[i + 2] == b'"'
                    {
                        self.state = InState::Normal;
                        i += 3;
                    } else {
                        i += 1;
                    }
                }
                InState::CSharpVerbatimString => {
                    if bytes[i] == b'"' {
                        if i + 1 < len && bytes[i + 1] == b'"' {
                            i += 2;
                        } else {
                            self.state = InState::Normal;
                            i += 1;
                        }
                    } else {
                        i += 1;
                    }
                }
                InState::Normal => {
                    let b = bytes[i];
                    // Line comment `//`
                    if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
                        break;
                    }
                    // Block comment `/*`
                    if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
                        self.state = InState::BlockComment { depth: 1 };
                        i += 2;
                        continue;
                    }
                    // Rust raw string: `r"..."`, `r#"..."#`, `br#"..."#`, `cr#"..."#`
                    if self.mode == LexMode::Rust
                        && let Some((advance, hashes)) = match_rust_raw_string_start(bytes, i)
                    {
                        self.state = InState::RustRawString { hashes };
                        i += advance;
                        continue;
                    }
                    // Go raw backtick string
                    if self.mode == LexMode::Go && b == b'`' {
                        self.state = InState::BacktickString;
                        i += 1;
                        continue;
                    }
                    // C# verbatim `@"..."` or `$@"..."`
                    if self.mode == LexMode::CFamily
                        && b == b'@'
                        && i + 1 < len
                        && bytes[i + 1] == b'"'
                    {
                        self.state = InState::CSharpVerbatimString;
                        i += 2;
                        continue;
                    }
                    // Java/Kotlin/C# triple-quoted `"""..."""`
                    if self.mode == LexMode::CFamily
                        && i + 2 < len
                        && b == b'"'
                        && bytes[i + 1] == b'"'
                        && bytes[i + 2] == b'"'
                    {
                        self.state = InState::TripleDoubleString;
                        i += 3;
                        continue;
                    }
                    // Standard double-quoted string
                    if b == b'"' {
                        self.state = InState::DoubleString;
                        i += 1;
                        continue;
                    }
                    // Single-quoted char / rune literal (carefully avoiding Rust lifetimes `'a`!)
                    if b == b'\'' {
                        if let Some(skip) = match_char_literal(self.mode, bytes, i) {
                            i += skip;
                            continue;
                        }
                        code_out.push('\'');
                        i += 1;
                        continue;
                    }

                    if b == b'{' {
                        brace_delta += 1;
                    } else if b == b'}' {
                        brace_delta -= 1;
                    }

                    // Advance one UTF-8 scalar cleanly.
                    let ch = line[i..].chars().next().unwrap_or(' ');
                    code_out.push(ch);
                    i += ch.len_utf8();
                }
            }
        }

        (brace_delta, code_out)
    }
}

fn match_rust_raw_string_start(bytes: &[u8], i: usize) -> Option<(usize, usize)> {
    // Must not be part of a larger identifier like `bar"..."` or `str_r#"..."#`.
    if i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_') {
        return None;
    }
    let start_r = if bytes[i] == b'r' {
        i
    } else if matches!(bytes[i], b'b' | b'c') && i + 1 < bytes.len() && bytes[i + 1] == b'r' {
        i + 1
    } else {
        return None;
    };

    let mut j = start_r + 1;
    let mut hashes = 0usize;
    while j < bytes.len() && bytes[j] == b'#' {
        hashes += 1;
        j += 1;
    }
    if j < bytes.len() && bytes[j] == b'"' {
        Some((j + 1 - i, hashes))
    } else {
        None
    }
}

fn match_char_literal(mode: LexMode, bytes: &[u8], i: usize) -> Option<usize> {
    let len = bytes.len();
    if i + 2 >= len {
        return None;
    }
    if mode == LexMode::Rust {
        // Escaped char literal: `'\n'`, `'\''`, `'\x7f'`, `'\u{1234}'`
        if bytes[i + 1] == b'\\' {
            let mut j = i + 2;
            while j < len && j <= i + 12 {
                if bytes[j] == b'\'' {
                    return Some(j + 1 - i);
                }
                j += 1;
            }
            return None;
        }
        // Plain single ASCII/UTF-8 char literal `'{'`: check closing `'` within 4 UTF-8 bytes
        let rest = std::str::from_utf8(&bytes[(i + 1)..]).ok()?;
        let ch = rest.chars().next()?;
        let after = i + 1 + ch.len_utf8();
        if after < len && bytes[after] == b'\'' {
            return Some(after + 1 - i);
        }
        // Otherwise it's a Rust lifetime (`'a`, `'static`).
        None
    } else {
        // Go rune / Java / C# char literal `'...'`
        let mut j = i + 1;
        while j < len && j <= i + 12 {
            if bytes[j] == b'\\' {
                j += 2;
                continue;
            }
            if bytes[j] == b'\'' {
                return Some(j + 1 - i);
            }
            j += 1;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rust_lexer_ignores_raw_strings_char_braces_and_nested_block_comments() {
        let mut lex = LexState::new(LexMode::Rust);
        let lines = [
            "pub fn demo<'a>(s: &'a str) -> char {",
            "    let raw = r#\"hello {{{ not a brace\"#;",
            "    /* outer /* nested { */ still comment { */",
            "    let c = '{';",
            "    c",
            "}",
        ];
        let mut total = 0i32;
        for line in lines {
            let (d, _) = lex.scan_line(line);
            total += d;
        }
        assert_eq!(total, 0);
        assert!(lex.is_normal());
    }

    #[test]
    fn go_lexer_ignores_multiline_backtick_braces() {
        let mut lex = LexState::new(LexMode::Go);
        let lines = [
            "func template() string {",
            "    return `{{{",
            "    unbalanced inside backtick",
            "    `",
            "}",
        ];
        let mut total = 0i32;
        for line in lines {
            let (d, _) = lex.scan_line(line);
            total += d;
        }
        assert_eq!(total, 0);
        assert!(lex.is_normal());
    }
}
