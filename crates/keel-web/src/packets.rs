//! git's packets ("pkt-lines") on their way to a client. If git is stopped
//! before it's done, another one can say why, which the client then shows.

/// A packet with `payload`: its length comes first, as four hex digits that
/// count themselves.
pub(crate) fn packet(payload: &str) -> String {
    format!("{:04x}{payload}", payload.len() + 4)
}

/// Follows the packets of an answer.
#[derive(Debug, Default)]
pub(crate) struct Packets {
    /// The next packet's length, as far as it's there.
    length: Vec<u8>,
    /// How much of the last packet is yet to come.
    left: usize,
    /// How that one starts.
    start: Vec<u8>,
    /// Packs and messages for people have begun. They come in packets whose
    /// first byte says what's in them: 1 is for the pack, 2 for progress, 3
    /// for errors.
    kinds: bool,
    /// Nothing follows, or these aren't packets.
    over: bool,
}

/// Comes before a pack in protocol v2.
const PACKFILE: &[u8] = b"packfile\n";

impl Packets {
    /// `chunk` was sent.
    pub(crate) fn passed(&mut self, mut chunk: &[u8]) {
        while !chunk.is_empty() && !self.over {
            let more = if self.left > 0 { self.left } else { 4 - self.length.len() };
            let (part, rest) = chunk.split_at(more.min(chunk.len()));
            chunk = rest;
            if self.left > 0 {
                self.left -= part.len();
                let more = PACKFILE.len() - self.start.len();
                self.start.extend_from_slice(&part[..more.min(part.len())]);
                self.kinds |= matches!(self.start[0], 1..=3) || self.start == PACKFILE;
                continue;
            }
            self.length.extend_from_slice(part);
            if !part.iter().all(u8::is_ascii_hexdigit) {
                self.over = true;
            } else if self.length.len() == 4 {
                // Shorter ones than four mark the end of something, 0 mostly
                // of everything.
                let length = value(&self.length);
                self.over = length == 0 && self.kinds;
                self.left = length.saturating_sub(4);
                self.length.clear();
                self.start.clear();
            }
        }
    }

    /// What to send for the client to say `why` there's no more, with the
    /// rest of the packet that was cut off, if one was. `None` if there's
    /// nothing to add.
    pub(crate) fn end_with(&self, why: &str) -> Option<Vec<u8>> {
        if self.over {
            return None;
        }
        let mut end = Vec::new();
        let (mut left, mut begun) = (self.left, !self.start.is_empty());
        if !self.length.is_empty() {
            let mut length = self.length.clone();
            length.resize(4, b'0');
            if value(&length) <= 4 {
                length[3] = b'5';
            }
            end.extend_from_slice(&length[self.length.len()..]);
            (left, begun) = (value(&length) - 4, false);
        }
        if left > 0 && !begun {
            end.push(2);
            left -= 1;
        }
        end.resize(end.len() + left, b' ');
        let last = if self.kinds { format!("\x03{why}\n") } else { format!("ERR {why}") };
        end.extend_from_slice(packet(&last).as_bytes());
        Some(end)
    }
}

/// The value of hex digits.
fn value(digits: &[u8]) -> usize {
    digits.iter().fold(0, |n, digit| n * 16 + char::from(*digit).to_digit(16).unwrap_or(0) as usize)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lengths_count_themselves() {
        assert_eq!(packet("# service=git-upload-pack\n"), "001e# service=git-upload-pack\n");
        assert_eq!((value(b"001e"), value(b"fFf0"), value(b"0000")), (30, 65520, 0));
    }

    /// The packets that `sent` consists of, all complete.
    fn read(mut sent: &[u8]) -> Vec<Vec<u8>> {
        let mut packets = Vec::new();
        while !sent.is_empty() {
            let end = value(&sent[..4]).max(4);
            packets.push(sent[4..end].to_vec());
            sent = &sent[end..];
        }
        packets
    }

    #[test]
    fn says_why_wherever_it_ends() {
        let refs = [packet("# service=git-upload-pack\n"), "0000".into(), packet(&format!("{} refs/heads/main\n", "1".repeat(40)))].concat();
        let pack = [packet("packfile\n"), packet("\x02Counting objects\r"), packet("\x01PACK and much more"), packet("\x01, and the end")].concat();
        // A push, once its answer has started: only signs of life at first.
        let push = [packet("\x01"), packet("\x01"), packet("\x02hello\n")].concat();
        for (answer, kinds_from) in [(refs, usize::MAX), (pack, 4 + PACKFILE.len()), (push, 4 + 1)] {
            for cut in 0..=answer.len() {
                let sent = &answer.as_bytes()[..cut];
                // In one piece, and byte by byte.
                let (mut whole, mut bytes) = (Packets::default(), Packets::default());
                whole.passed(sent);
                sent.chunks(1).for_each(|byte| bytes.passed(byte));
                let end = whole.end_with("no more").unwrap();
                assert_eq!(bytes.end_with("no more").unwrap(), end, "{cut}");
                let packets = read(&[sent, &end].concat());
                let (last, others) = packets.split_last().unwrap();
                if cut < kinds_from {
                    assert_eq!(last, b"ERR no more", "{cut}");
                } else {
                    assert_eq!(last, b"\x03no more\n", "{cut}");
                    assert!(others.iter().all(|p| p == PACKFILE || matches!(p[0], 1..=3)), "{cut} {others:?}");
                }
            }
        }
        let after = |sent: &str| {
            let mut packets = Packets::default();
            packets.passed(sent.as_bytes());
            packets.end_with("x").map(|end| String::from_utf8(end).unwrap())
        };
        // A list of refs can be over, or not begun.
        assert_eq!(after("0000").as_deref(), Some("0009ERR x"));
        // A pack is, or it's something else.
        assert_eq!(after(&format!("{}0000", packet("\x01PACK"))), None);
        assert_eq!(after("PACK"), None);
    }
}
