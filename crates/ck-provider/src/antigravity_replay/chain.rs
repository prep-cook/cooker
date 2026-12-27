//! The context fingerprint chain of a request.

use super::*;

/// The SHA-256 of the replay context so far.
#[derive(Clone, Default)]
struct Running {
    hasher: Sha256,
    wrote: bool,
}

impl Running {
    fn write(&mut self, data: &[u8]) {
        if !data.is_empty() {
            self.hasher.update(data);
            self.wrote = true;
        }
    }

    /// The empty fingerprint until a byte was hashed.
    fn sum(&self) -> String {
        if self.wrote {
            hex(&self.hasher.clone().finalize())
        } else {
            String::new()
        }
    }
}

/// The running fingerprint kept at every content boundary, so that after content `n` is
/// rewritten only the contents from `n` on are hashed again.
pub(super) struct Chain {
    /// After the head and after each content hashed so far.
    marks: Vec<(Running, String)>,
    /// The most contents ever hashed: hashing one of them again is work replay is charged.
    reached: usize,
}

impl Chain {
    /// The head: system instruction, tools and tool config.
    pub(super) fn new(payload: &[u8], valid: bool) -> Self {
        let mut head = Running::default();
        if valid {
            for path in ["request.systemInstruction", "request.tools", "request.toolConfig"] {
                let value = gj::get(payload, path);
                if value.exists() {
                    head.write(path.as_bytes());
                    head.write(b"\x00");
                    head.write(&canonical(value.raw()));
                    head.write(b"\x00");
                }
            }
        }
        let sum = head.sum();
        Chain {
            marks: vec![(head, sum)],
            reached: 0,
        }
    }

    /// Forgets every sum that covers content `content` or a later one.
    pub(super) fn rewind(&mut self, content: usize) {
        self.marks.truncate(content + 1);
    }

    /// The sum before content `before` (at most `contents.len()`), and the bytes of the
    /// contents hashed a second time for it.
    pub(super) fn before(&mut self, contents: &[Content<'_>], before: usize) -> (String, usize) {
        let mut again = 0;
        while self.marks.len() <= before {
            let at = self.marks.len() - 1;
            let content = &contents[at];
            if at < self.reached {
                again += content.content.raw().len();
            }
            self.reached = self.reached.max(at + 1);
            let mut running = self.marks[at].0.clone();
            running.write(lower_bytes(trim_space(&content.content.get("role").bytes())).as_bytes());
            running.write(b"\x00");
            for part in &content.parts {
                let mut normalized = part.raw().to_vec();
                for path in SIGNATURE_FIELDS {
                    delete_go(&mut normalized, path);
                }
                running.write(&canonical(&normalized));
                running.write(b"\x00");
            }
            let sum = running.sum();
            self.marks.push((running, sum));
        }
        (self.marks[before].1.clone(), again)
    }
}
