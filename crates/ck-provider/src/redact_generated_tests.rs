use super::*;

/// splitmix64, so every run generates the same texts.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.below(items.len())]
    }
}

/// URLs whose `S` and `T` stand for secrets: userinfo, query values and fragments.
const SHAPES: &[&str] = &[
    "https://user:S@host.example/p",
    "https://S@host.example/",
    "https://u:S@T@h.example:8443/p",
    "https://u%3AS@h.example/",
    "//user:S@host.example/p",
    "http://host.example/p?k=S&j=T",
    "/v1/x?key=S#T",
    "https://host.example/p#S",
    "a/b?k=S",
    "callback?code=S",
    "?code=S",
    "#S",
    "next?S",
    // An opaque `scheme:key` is a scheme only where its run of scheme bytes starts with a
    // letter, so these start a word.
    " https:S",
    " a1:S",
    // An escaped quote, and a reference that ends in punctuation before its `@`.
    "http://h.example/?code=a\\\"S",
    "//S]@h.example/",
    "//S\\@h.example/",
    "redis:S@host.example",
    "mailto:S@host.example",
    "https://host.example/r/https://u:S@x.example/a",
    "/r/https://u:S@x.example/a",
    "https://host.example/a//u:S@x.example/",
    "https://user:S://host",
    "//user:S://host",
    "https://user:S//host",
    "https://host.example/?next=https://u:S@x.example/",
    "foo//user:S@host",
    "x.y/https://u:S@h.example",
    "https://u:S/x@h.example/",
    "https://u:S?x@h.example/",
    "https://u:S#x@h.example/",
    "http://u:S@[::1]:80/",
    "https://h.example/p:S@x",
];

/// Shapes holding a space, which only a quoted value keeps in one word.
const SPACED: &[&str] = &[
    "http://h.example/?code=prefix S",
    " //u:S@h.example/a b",
    "//S @h.example/",
    "http://h.example/?code=prefix\nS",
];

/// Quotes first, then the other wrappings.
const WRAPS: &[(&str, &str)] = &[
    ("\"", "\""),
    // A quoted URL inside a JSON string.
    ("\"{\\\"u\\\":\\\"", "\\\"}\""),
    ("'", "'"),
    ("<", ">"),
    ("`", "`"),
    ("", ""),
    ("\" ", "\""),
    ("(", ")"),
    ("[", "]"),
    ("{", "}"),
    ("x=", ""),
];

const SEPARATORS: &[&str] = &[
    "", " ", "\n", "\t", "\r\n", "\\\"", ",", ";", ":", "=", "\"", "'", "(", ")", "<", ">", "[", "]", "{", "}", "`",
    "é", "中", "?", "#", "/", "@", "\\", "&", ".", "-",
];

/// A random text of words, long tokens, separators and secret-bearing URLs. Secrets are
/// the only upper-case letters in it.
fn generated(rng: &mut Rng) -> String {
    let mut text = String::new();
    for _ in 0..1 + rng.below(8) {
        match rng.below(5) {
            0 | 1 => {
                let (shape, (open, close)) = match rng.below(6) {
                    0 => (rng.pick(SPACED), rng.pick(&WRAPS[..5])),
                    _ => (rng.pick(SHAPES), rng.pick(WRAPS)),
                };
                let mut url = String::new();
                for c in shape.chars() {
                    match c {
                        'S' | 'T' => url.extend((0..4 + rng.below(12)).map(|_| (b'A' + rng.below(26) as u8) as char)),
                        c => url.push(c),
                    }
                }
                text.extend([open, &url, close]);
            }
            2 => {
                const LONG: &[u8] = b"abcdefqrstuvwxyz0123456789+/=._-";
                text.extend((0..100 + rng.below(1900)).map(|_| rng.pick(LONG) as char));
            }
            _ => {
                const WORD: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
                text.extend((0..1 + rng.below(8)).map(|_| rng.pick(WORD) as char));
            }
        }
        text.push_str(rng.pick(SEPARATORS));
    }
    text
}

/// `parts` of one text as a log writes them: [`Pieces`] with an event header between
/// them, under the hold limit `hold`.
fn parted(parts: &[&[u8]], hold: usize) -> String {
    let mut out = Vec::new();
    let mut pieces = Pieces::holding(hold);
    for (i, part) in parts.iter().enumerate() {
        if i > 0 {
            pieces.cut(&mut out).unwrap();
            write(b"\n\ntimestamp: t\nevent: x\n", &mut out).unwrap();
        }
        pieces.push(part, &mut out).unwrap();
    }
    pieces.finish(&mut out).unwrap();
    // A cut may split a character; the secrets are ASCII.
    String::from_utf8_lossy(&out).into_owned()
}

/// A text in parts fails closed where a part ends in a word that the next part may carry
/// on into a credential, and nowhere else.
#[test]
fn parts_fail_closed_where_a_credential_may_go_on() {
    const HEADER: &str = "\n\ntimestamp: t\nevent: x\n";
    for (parts, want) in [
        // The next part goes on with the redacted word, and loses the rest of its line.
        (&["wss://user:", "sk-review-secret@host/ x"][..], "<redacted url>||"),
        (
            &["see https://h.example/?k=", "sk-review-secret end"],
            "see <redacted url>||",
        ),
        (&["dsn=redis:sk-rev", "iew-secret@host end"], "<redacted url>||"),
        (&["callback?code=", "sk-review-secret"], "<redacted url>||"),
        (&["a//user", ":sk-review-secret@h b\nc"], "<redacted url>||\nc"),
        (
            &["http://127.0.0.1/?k=", "'http://127.0.0.1/'sk-review-secret end"],
            "<redacted url>||",
        ),
        (
            &["x <http://h.example/?code=a", " sk-review-secret> y\nz"],
            "x <redacted url>||\n",
        ),
        // So does any word a part ends in, whatever its last byte.
        (&["total 12", "x y"], "total <redacted url>||"),
        (&["//sk-review-secret]", "@127.0.0.1/"], "<redacted url>||"),
        (&["//sk-review-secret\\", "@127.0.0.1/"], "<redacted url>||"),
        (&["\"//sk-review-secret ", "@127.0.0.1/\""], "\"<redacted url>||\""),
        (&["total 12}", "x y\nz"], "total <redacted url>||\nz"),
        (&[r#"{"input":[]}"#, r#"{"type":"x"}"#], r#"{"input"<redacted url>||"#),
        // A part that ends between words ends nothing.
        (&["see a.example ", "x"], "see a.example ||x"),
        (&["a \"b\"", "c"], "a \"b\"||c"),
    ] {
        let parts: Vec<&[u8]> = parts.iter().map(|p| p.as_bytes()).collect();
        assert_eq!(parted(&parts, scan::HOLD), want.replace("||", HEADER), "{parts:?}");
    }
}

/// Generated texts with secrets in URLs of every shape, wrapping and neighbour: copying
/// a text in pieces gives what redacting it whole gives, wherever reads end, and no
/// secret byte prints either way. Under a 16-byte hold limit only the second holds. The
/// same text cut into parts with an event header between them gives the whole text's
/// output when the cut falls between words, and prints no secret byte at any cut or
/// random set of cuts. `CK_REDACT_CASES` sets the number of texts for a longer run.
#[test]
fn copying_in_pieces_equals_redacting_whole() {
    const HEADER: &str = "\n\ntimestamp: t\nevent: x\n";
    let cases = std::env::var("CK_REDACT_CASES").map_or(200, |n| n.parse().unwrap());
    let mut rng = Rng(0x5eed_c0de_2026_1116);
    for case in 0..cases {
        let text = generated(&mut rng);
        let bytes_text = text.as_bytes();
        let whole = urls_in(&text).into_owned();
        let leaks = |got: &str| got.bytes().any(|b| b.is_ascii_uppercase());
        assert!(!leaks(&whole), "case {case}: {text:?} printed {whole:?}");
        let one_byte: Vec<&[u8]> = bytes_text.chunks(1).collect();
        assert_eq!(
            copied(&one_byte, scan::HOLD),
            whole,
            "case {case}: {text:?} byte by byte"
        );
        let small = copied(&one_byte, 16);
        assert!(!leaks(&small), "case {case}: {text:?} printed {small:?} under hold 16");
        assert_eq!(
            parted(&[bytes_text], scan::HOLD),
            whole,
            "case {case}: {text:?} in one part"
        );
        for cut in 0..=bytes_text.len() {
            let pieces = [&bytes_text[..cut], &bytes_text[cut..]];
            assert_eq!(copied(&pieces, scan::HOLD), whole, "case {case}: {text:?} cut at {cut}");
            let small = copied(&pieces, 16);
            assert!(!leaks(&small), "case {case}: {text:?} cut at {cut} printed {small:?}");
            let parts = parted(&pieces, scan::HOLD);
            assert!(
                !leaks(&parts),
                "case {case}: {text:?} parted at {cut} printed {parts:?}"
            );
            // A byte ends a word where no odd run of `\` escapes it.
            let escaped = bytes_text[..cut.saturating_sub(1)]
                .iter()
                .rev()
                .take_while(|b| **b == b'\\')
                .count()
                % 2
                == 1;
            if cut == 0 || (scan::stop(bytes_text[cut - 1]) && !escaped) {
                assert_eq!(
                    parts.replacen(HEADER, "", 1),
                    whole,
                    "case {case}: {text:?} parted between words at {cut}"
                );
            }
        }
        let mut cuts: Vec<usize> = (0..1 + rng.below(6)).map(|_| rng.below(bytes_text.len() + 1)).collect();
        cuts.sort_unstable();
        let parts: Vec<&[u8]> = [0]
            .iter()
            .chain(&cuts)
            .zip(cuts.iter().chain([&bytes_text.len()]))
            .map(|(from, to)| &bytes_text[*from..*to])
            .collect();
        for hold in [scan::HOLD, 16] {
            let got = parted(&parts, hold);
            assert!(!leaks(&got), "case {case}: {parts:?} under hold {hold} printed {got:?}");
        }
    }
}
