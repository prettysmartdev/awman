//! Answer only ConPTY's initial cursor inheritance query. Each bridge owns a
//! fresh terminal at row 1, column 1, even when no viewer is attached.

use std::borrow::Cow;

const QUERY: &[u8] = b"\x1b[6n";
const REPLY: &[u8] = b"\x1b[1;1R";

#[derive(Default)]
pub(super) struct ConptyStartup {
    pending: Vec<u8>,
    finished: bool,
}

impl ConptyStartup {
    pub(super) fn feed<'a>(
        &mut self,
        bytes: &'a [u8],
        mut reply: impl FnMut(&[u8]),
    ) -> Cow<'a, [u8]> {
        if self.finished {
            return Cow::Borrowed(bytes);
        }
        for (index, byte) in bytes.iter().enumerate() {
            self.pending.push(*byte);
            if !QUERY.starts_with(&self.pending) {
                self.finished = true;
                self.pending.extend_from_slice(&bytes[index + 1..]);
                return Cow::Owned(std::mem::take(&mut self.pending));
            }
            if self.pending.len() == QUERY.len() {
                self.finished = true;
                self.pending.clear();
                reply(REPLY);
                return Cow::Borrowed(&bytes[index + 1..]);
            }
        }
        Cow::Borrowed(&[])
    }

    pub(super) fn finish(&mut self) -> Vec<u8> {
        self.finished = true;
        std::mem::take(&mut self.pending)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_query_is_answered_once_across_every_chunk_boundary() {
        let wire = b"\x1b[6nhello\x1b[6n";
        for split in 0..=wire.len() {
            let mut startup = ConptyStartup::default();
            let mut replies = Vec::new();
            let mut output = Vec::new();
            for chunk in [&wire[..split], &wire[split..]] {
                output.extend_from_slice(&startup.feed(chunk, |r| replies.push(r.to_vec())));
            }
            output.extend(startup.finish());
            assert_eq!(replies, [REPLY]);
            assert_eq!(output, b"hello\x1b[6n");
        }
    }

    #[test]
    fn other_output_and_incomplete_queries_are_preserved_without_replies() {
        for wire in [
            b"hello\x1b[6n".as_slice(),
            b"\x1b[?6n",
            b"\x1b[",
            b"\x1b]7501;state=done\x07",
        ] {
            let mut startup = ConptyStartup::default();
            let mut output = Vec::new();
            for byte in wire {
                output.extend_from_slice(&startup.feed(std::slice::from_ref(byte), |_| {
                    panic!("not a startup query")
                }));
            }
            output.extend(startup.finish());
            assert_eq!(output, wire);
        }
    }
}
