// Taps OSC 52 clipboard writes out of terminal output without altering it
// Handles sequences split across reads and both BEL and ST endings
use base64::{
    Engine, alphabet,
    engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig},
};

const LENIENT: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

const PREFIX: &[u8] = b"52;";
const MAX_B64: usize = (crate::proto::MAX_ENTRY as usize) / 3 * 4 + 8;

#[derive(Clone, Copy, PartialEq, Eq)]
enum St {
    Ground,
    Esc,
    Prefix(u8),
    Sel,
    Data,
    DataEsc,
}

pub struct Tap {
    st: St,
    sel_len: u8,
    buf: Vec<u8>,
}

impl Tap {
    pub fn new() -> Self {
        Self { st: St::Ground, sel_len: 0, buf: Vec::new() }
    }

    pub fn feed(&mut self, chunk: &[u8]) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        for &b in chunk {
            let st = self.st;
            self.st = match st {
                St::Ground => {
                    if b == 0x1b { St::Esc } else { St::Ground }
                }
                St::Esc => match b {
                    b']' => St::Prefix(0),
                    0x1b => St::Esc,
                    _ => St::Ground,
                },
                St::Prefix(n) => {
                    if b == PREFIX[n as usize] {
                        if n as usize + 1 == PREFIX.len() {
                            self.sel_len = 0;
                            St::Sel
                        } else {
                            St::Prefix(n + 1)
                        }
                    } else if b == 0x1b {
                        St::Esc
                    } else {
                        St::Ground
                    }
                }
                St::Sel => match b {
                    b';' => {
                        self.buf.clear();
                        St::Data
                    }
                    0x1b => St::Esc,
                    _ => {
                        self.sel_len += 1;
                        if self.sel_len > 16 { St::Ground } else { St::Sel }
                    }
                },
                St::Data => match b {
                    0x07 => {
                        self.finish(&mut out);
                        St::Ground
                    }
                    0x1b => St::DataEsc,
                    _ => {
                        if self.buf.len() < MAX_B64 {
                            self.buf.push(b);
                            St::Data
                        } else {
                            self.buf.clear();
                            St::Ground
                        }
                    }
                },
                St::DataEsc => {
                    if b == b'\\' {
                        self.finish(&mut out);
                        St::Ground
                    } else if b == 0x1b {
                        St::Esc
                    } else {
                        self.buf.clear();
                        St::Ground
                    }
                }
            };
        }
        out
    }

    fn finish(&mut self, out: &mut Vec<Vec<u8>>) {
        // Ignore queries, since the terminal answers them
        if self.buf.as_slice() != b"?" {
            self.buf.retain(|b| !b.is_ascii_whitespace());
            if let Ok(bytes) = LENIENT.decode(&self.buf) {
                if !bytes.is_empty() {
                    out.push(bytes);
                }
            }
        }
        self.buf.clear();
    }
}

pub fn encode(data: &[u8]) -> Vec<u8> {
    let mut v = b"\x1b]52;c;".to_vec();
    v.extend_from_slice(base64::engine::general_purpose::STANDARD.encode(data).as_bytes());
    v.push(0x07);
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_across_chunks() {
        let mut t = Tap::new();
        let seq = b"hi \x1b]52;c;aGVsbG8=\x07 bye";
        let mut got = Vec::new();
        for c in seq.chunks(3) {
            got.extend(t.feed(c));
        }
        assert_eq!(got, vec![b"hello".to_vec()]);
    }

    #[test]
    fn st_terminator_unpadded_and_query() {
        let mut t = Tap::new();
        assert!(t.feed(b"\x1b]52;c;?\x07").is_empty());
        assert_eq!(t.feed(b"\x1b]52;;aGk\x1b\\"), vec![b"hi".to_vec()]);
    }

    #[test]
    fn ignores_other_osc() {
        let mut t = Tap::new();
        assert!(t.feed(b"\x1b]0;title\x07\x1b]8;;http://x\x1b\\").is_empty());
    }

    #[test]
    fn roundtrip() {
        let mut t = Tap::new();
        assert_eq!(t.feed(&encode(b"abc\xffdef")), vec![b"abc\xffdef".to_vec()]);
    }
}
