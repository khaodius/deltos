//! Commands as typed in the editor, the way `redis-cli` reads them: one command per line,
//! words split on spaces, `"double quotes"` with backslash escapes (`\n`, `\t`, `\"`,
//! `\\`, `\xHH`) and `'single quotes'` taken as written apart from `\'`. A quoted word may
//! run over several lines. Lines starting with `#` or `//` are comments.

use std::ops::Range;

/// One command: its words, and where it sits in the text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Command {
    pub args: Vec<Vec<u8>>,
    pub range: Range<usize>,
}

impl Command {
    /// The command's name, uppercased.
    pub fn name(&self) -> String {
        self.args
            .first()
            .map(|a| String::from_utf8_lossy(a).to_ascii_uppercase())
            .unwrap_or_default()
    }
}

/// Byte ranges of the commands in `text`, for the editor. Text that does not parse still
/// gets ranges, so the editor can point at it.
pub fn statement_ranges(text: &str) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let mut parser = Parser::new(text);
    loop {
        match parser.next_command() {
            Ok(Some(command)) => out.push(command.range),
            Ok(None) => break,
            Err((_, range)) => {
                out.push(range);
                break;
            }
        }
    }
    out
}

/// Every command in `text`, or the first error.
pub fn parse(text: &str) -> Result<Vec<Command>, String> {
    let mut parser = Parser::new(text);
    let mut out = Vec::new();
    loop {
        match parser.next_command() {
            Ok(Some(command)) => out.push(command),
            Ok(None) => return Ok(out),
            Err((message, _)) => return Err(message),
        }
    }
}

struct Parser<'a> {
    text: &'a str,
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Parser<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            text,
            bytes: text.as_bytes(),
            at: 0,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.at).copied()
    }

    /// Skips blank space, blank lines and comment lines before a command.
    fn skip_to_command(&mut self) {
        loop {
            while self.peek().is_some_and(|c| c.is_ascii_whitespace()) {
                self.at += 1;
            }
            let rest = &self.text[self.at..];
            if rest.starts_with('#') || rest.starts_with("//") {
                match rest.find('\n') {
                    Some(i) => self.at += i + 1,
                    None => self.at = self.bytes.len(),
                }
            } else {
                return;
            }
        }
    }

    fn next_command(&mut self) -> Result<Option<Command>, (String, Range<usize>)> {
        self.skip_to_command();
        if self.at >= self.bytes.len() {
            return Ok(None);
        }
        let start = self.at;
        let mut args = Vec::new();
        loop {
            // Every blank but the line break, which ends the command; a bare word stops
            // at the same blanks, so this always moves on.
            while self
                .peek()
                .is_some_and(|c| c.is_ascii_whitespace() && c != b'\n')
            {
                self.at += 1;
            }
            match self.peek() {
                None | Some(b'\n') => break,
                Some(_) => {
                    let word_start = self.at;
                    let word = self.word().map_err(|message| {
                        let end = self.text[word_start..]
                            .find('\n')
                            .map_or(self.bytes.len(), |i| word_start + i);
                        (message, start..end)
                    })?;
                    args.push(word);
                }
            }
        }
        let end = self.text[..self.at].trim_end().len().max(start);
        Ok(Some(Command {
            args,
            range: start..end,
        }))
    }

    /// One word, quoted or bare.
    fn word(&mut self) -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        match self.peek() {
            Some(b'"') => {
                self.at += 1;
                loop {
                    match self.peek() {
                        None => return Err("A double quote is not closed.".into()),
                        Some(b'"') => {
                            self.at += 1;
                            break;
                        }
                        Some(b'\\') => {
                            self.at += 1;
                            let Some(c) = self.peek() else {
                                return Err("A double quote is not closed.".into());
                            };
                            self.at += 1;
                            match c {
                                b'n' => out.push(b'\n'),
                                b'r' => out.push(b'\r'),
                                b't' => out.push(b'\t'),
                                b'b' => out.push(8),
                                b'a' => out.push(7),
                                b'x' => {
                                    let hex = self
                                        .bytes
                                        .get(self.at..self.at + 2)
                                        .filter(|h| h.iter().all(u8::is_ascii_hexdigit))
                                        .and_then(|h| {
                                            u8::from_str_radix(std::str::from_utf8(h).ok()?, 16)
                                                .ok()
                                        });
                                    match hex {
                                        Some(byte) => {
                                            out.push(byte);
                                            self.at += 2;
                                        }
                                        None => out.push(b'x'),
                                    }
                                }
                                other => out.push(other),
                            }
                        }
                        Some(c) => {
                            out.push(c);
                            self.at += 1;
                        }
                    }
                }
            }
            Some(b'\'') => {
                self.at += 1;
                loop {
                    match self.peek() {
                        None => return Err("A single quote is not closed.".into()),
                        Some(b'\'') => {
                            self.at += 1;
                            break;
                        }
                        Some(b'\\') if self.bytes.get(self.at + 1) == Some(&b'\'') => {
                            out.push(b'\'');
                            self.at += 2;
                        }
                        Some(c) => {
                            out.push(c);
                            self.at += 1;
                        }
                    }
                }
            }
            _ => {
                while let Some(c) = self.peek() {
                    if c.is_ascii_whitespace() {
                        break;
                    }
                    out.push(c);
                    self.at += 1;
                }
                return Ok(out);
            }
        }
        // A closing quote must end the word.
        if self.peek().is_some_and(|c| !c.is_ascii_whitespace()) {
            return Err("A closing quote must be followed by a space.".into());
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(text: &str) -> Vec<Vec<String>> {
        parse(text)
            .expect("parse")
            .into_iter()
            .map(|c| {
                c.args
                    .into_iter()
                    .map(|a| String::from_utf8_lossy(&a).into_owned())
                    .collect()
            })
            .collect()
    }

    #[test]
    fn reads_commands_like_redis_cli() {
        assert_eq!(
            words("SET k \"a b\\n\"\n# note\n\nGET 'it\\'s'\n  HSET h f \"\\x41\""),
            [
                vec!["SET", "k", "a b\n"],
                vec!["GET", "it's"],
                vec!["HSET", "h", "f", "A"]
            ]
        );
        assert_eq!(
            words("SET k \"two\nlines\""),
            [vec!["SET", "k", "two\nlines"]]
        );
        assert!(parse("SET k \"open").is_err());
        // Any blank separates words, a form feed too.
        assert_eq!(words("GET\x0ckey\x0c"), [vec!["GET", "key"]]);
        assert_eq!(words("SET k \"\\x+1\""), [vec!["SET", "k", "x+1"]]);
        assert!(parse("SET k \"a\"b").is_err());
    }

    #[test]
    fn finds_ranges() {
        let text = "PING\n\n  GET a  \n// x\nSET b 1";
        let ranges = statement_ranges(text);
        let parts: Vec<&str> = ranges.iter().map(|r| &text[r.clone()]).collect();
        assert_eq!(parts, ["PING", "GET a", "SET b 1"]);
        assert_eq!(statement_ranges("GET \"x\nPING").len(), 1);
    }
}
