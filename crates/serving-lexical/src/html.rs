//! HTML stripping with the rules of Lucene's `HTMLStripCharFilter`
//! (Elasticsearch's `html_strip` character filter): a port of the rules of
//! Lucene 5.4 `HTMLStripCharFilter.jflex` (Apache License 2.0), without its
//! escaped-tags option.
//!
//! What matters for matching is which text survives, in particular around
//! markup that is not well formed:
//!
//! * a start tag is `<`, optional space, a name, then either nothing or `=`
//!   or white space followed by anything but `<` and `>`, up to the first
//!   `>`. Quotes do not protect a `>` (except in `on...=` event attributes),
//!   and when the tail does not fit (`<span style="a<b>`), the part read so
//!   far (`<span`) stays in the text;
//! * an end tag is `</`, name, optional space, `>`; anything else stays;
//! * inline elements vanish, other elements, `<br>`, `<script>` and `<style>`
//!   with their content become a line break;
//! * comments, `<!...>` and `<?...?>` vanish, CDATA content is kept;
//! * character references need their `;`. Named ones are the HTML 4 set;
//! * the end of the text finishes a tag that stops right after its name
//!   (`<p`, `</p`: dropped) and a character reference (`&amp`).

const INLINE: &[&str] = &[
    "a", "abbr", "acronym", "b", "basefont", "bdo", "big", "cite", "code", "dfn", "em", "font",
    "i", "img", "input", "kbd", "label", "q", "s", "samp", "select", "small", "span", "strike",
    "strong", "sub", "sup", "textarea", "tt", "u", "var",
];

const EVENTS: &[&str] = &[
    "abort",
    "blur",
    "change",
    "click",
    "dblclick",
    "error",
    "focus",
    "keydown",
    "keypress",
    "keyup",
    "load",
    "mousedown",
    "mousemove",
    "mouseout",
    "mouseover",
    "mouseup",
    "reset",
    "select",
    "submit",
    "unload",
];

/// `HTMLCharacterEntities.jflex`: name -> code point (`nbsp` is a space).
#[rustfmt::skip]
const ENTITIES: &[(&str, u32)] = &[
    ("AElig", 0xC6), ("AMP", 0x26), ("Aacute", 0xC1), ("Acirc", 0xC2), ("Agrave", 0xC0),
    ("Alpha", 0x391), ("Aring", 0xC5), ("Atilde", 0xC3), ("Auml", 0xC4), ("Beta", 0x392),
    ("COPY", 0xA9), ("Ccedil", 0xC7), ("Chi", 0x3A7), ("Dagger", 0x2021), ("Delta", 0x394),
    ("ETH", 0xD0), ("Eacute", 0xC9), ("Ecirc", 0xCA), ("Egrave", 0xC8), ("Epsilon", 0x395),
    ("Eta", 0x397), ("Euml", 0xCB), ("GT", 0x3E), ("Gamma", 0x393), ("Iacute", 0xCD),
    ("Icirc", 0xCE), ("Igrave", 0xCC), ("Iota", 0x399), ("Iuml", 0xCF), ("Kappa", 0x39A),
    ("LT", 0x3C), ("Lambda", 0x39B), ("Mu", 0x39C), ("Ntilde", 0xD1), ("Nu", 0x39D),
    ("OElig", 0x152), ("Oacute", 0xD3), ("Ocirc", 0xD4), ("Ograve", 0xD2), ("Omega", 0x3A9),
    ("Omicron", 0x39F), ("Oslash", 0xD8), ("Otilde", 0xD5), ("Ouml", 0xD6), ("Phi", 0x3A6),
    ("Pi", 0x3A0), ("Prime", 0x2033), ("Psi", 0x3A8), ("QUOT", 0x22), ("REG", 0xAE),
    ("Rho", 0x3A1), ("Scaron", 0x160), ("Sigma", 0x3A3), ("THORN", 0xDE), ("Tau", 0x3A4),
    ("Theta", 0x398), ("Uacute", 0xDA), ("Ucirc", 0xDB), ("Ugrave", 0xD9), ("Upsilon", 0x3A5),
    ("Uuml", 0xDC), ("Xi", 0x39E), ("Yacute", 0xDD), ("Yuml", 0x178), ("Zeta", 0x396),
    ("aacute", 0xE1), ("acirc", 0xE2), ("acute", 0xB4), ("aelig", 0xE6), ("agrave", 0xE0),
    ("alefsym", 0x2135), ("alpha", 0x3B1), ("amp", 0x26), ("and", 0x2227), ("ang", 0x2220),
    ("apos", 0x27), ("aring", 0xE5), ("asymp", 0x2248), ("atilde", 0xE3), ("auml", 0xE4),
    ("bdquo", 0x201E), ("beta", 0x3B2), ("brvbar", 0xA6), ("bull", 0x2022), ("cap", 0x2229),
    ("ccedil", 0xE7), ("cedil", 0xB8), ("cent", 0xA2), ("chi", 0x3C7), ("circ", 0x2C6),
    ("clubs", 0x2663), ("cong", 0x2245), ("copy", 0xA9), ("crarr", 0x21B5), ("cup", 0x222A),
    ("curren", 0xA4), ("dArr", 0x21D3), ("dagger", 0x2020), ("darr", 0x2193), ("deg", 0xB0),
    ("delta", 0x3B4), ("diams", 0x2666), ("divide", 0xF7), ("eacute", 0xE9), ("ecirc", 0xEA),
    ("egrave", 0xE8), ("empty", 0x2205), ("emsp", 0x2003), ("ensp", 0x2002), ("epsilon", 0x3B5),
    ("equiv", 0x2261), ("eta", 0x3B7), ("eth", 0xF0), ("euml", 0xEB), ("euro", 0x20AC),
    ("exist", 0x2203), ("fnof", 0x192), ("forall", 0x2200), ("frac12", 0xBD), ("frac14", 0xBC),
    ("frac34", 0xBE), ("frasl", 0x2044), ("gamma", 0x3B3), ("ge", 0x2265), ("gt", 0x3E),
    ("hArr", 0x21D4), ("harr", 0x2194), ("hearts", 0x2665), ("hellip", 0x2026), ("iacute", 0xED),
    ("icirc", 0xEE), ("iexcl", 0xA1), ("igrave", 0xEC), ("image", 0x2111), ("infin", 0x221E),
    ("int", 0x222B), ("iota", 0x3B9), ("iquest", 0xBF), ("isin", 0x2208), ("iuml", 0xEF),
    ("kappa", 0x3BA), ("lArr", 0x21D0), ("lambda", 0x3BB), ("lang", 0x2329), ("laquo", 0xAB),
    ("larr", 0x2190), ("lceil", 0x2308), ("ldquo", 0x201C), ("le", 0x2264), ("lfloor", 0x230A),
    ("lowast", 0x2217), ("loz", 0x25CA), ("lrm", 0x200E), ("lsaquo", 0x2039), ("lsquo", 0x2018),
    ("lt", 0x3C), ("macr", 0xAF), ("mdash", 0x2014), ("micro", 0xB5), ("middot", 0xB7),
    ("minus", 0x2212), ("mu", 0x3BC), ("nabla", 0x2207), ("nbsp", 0x20), ("ndash", 0x2013),
    ("ne", 0x2260), ("ni", 0x220B), ("not", 0xAC), ("notin", 0x2209), ("nsub", 0x2284),
    ("ntilde", 0xF1), ("nu", 0x3BD), ("oacute", 0xF3), ("ocirc", 0xF4), ("oelig", 0x153),
    ("ograve", 0xF2), ("oline", 0x203E), ("omega", 0x3C9), ("omicron", 0x3BF), ("oplus", 0x2295),
    ("or", 0x2228), ("ordf", 0xAA), ("ordm", 0xBA), ("oslash", 0xF8), ("otilde", 0xF5),
    ("otimes", 0x2297), ("ouml", 0xF6), ("para", 0xB6), ("part", 0x2202), ("permil", 0x2030),
    ("perp", 0x22A5), ("phi", 0x3C6), ("pi", 0x3C0), ("piv", 0x3D6), ("plusmn", 0xB1),
    ("pound", 0xA3), ("prime", 0x2032), ("prod", 0x220F), ("prop", 0x221D), ("psi", 0x3C8),
    ("quot", 0x22), ("rArr", 0x21D2), ("radic", 0x221A), ("rang", 0x232A), ("raquo", 0xBB),
    ("rarr", 0x2192), ("rceil", 0x2309), ("rdquo", 0x201D), ("real", 0x211C), ("reg", 0xAE),
    ("rfloor", 0x230B), ("rho", 0x3C1), ("rlm", 0x200F), ("rsaquo", 0x203A), ("rsquo", 0x2019),
    ("sbquo", 0x201A), ("scaron", 0x161), ("sdot", 0x22C5), ("sect", 0xA7), ("shy", 0xAD),
    ("sigma", 0x3C3), ("sigmaf", 0x3C2), ("sim", 0x223C), ("spades", 0x2660), ("sub", 0x2282),
    ("sube", 0x2286), ("sum", 0x2211), ("sup", 0x2283), ("sup1", 0xB9), ("sup2", 0xB2),
    ("sup3", 0xB3), ("supe", 0x2287), ("szlig", 0xDF), ("tau", 0x3C4), ("there4", 0x2234),
    ("theta", 0x3B8), ("thetasym", 0x3D1), ("thinsp", 0x2009), ("thorn", 0xFE), ("tilde", 0x2DC),
    ("times", 0xD7), ("trade", 0x2122), ("uArr", 0x21D1), ("uacute", 0xFA), ("uarr", 0x2191),
    ("ucirc", 0xFB), ("ugrave", 0xF9), ("uml", 0xA8), ("upsih", 0x3D2), ("upsilon", 0x3C5),
    ("uuml", 0xFC), ("weierp", 0x2118), ("xi", 0x3BE), ("yacute", 0xFD), ("yen", 0xA5),
    ("yuml", 0xFF), ("zeta", 0x3B6), ("zwj", 0x200D), ("zwnj", 0x200C),
];

fn name_start(c: char) -> bool {
    c == ':' || c == '_' || c.is_alphabetic()
}

fn name_part(c: char) -> bool {
    matches!(c, '-' | '.' | ':' | '_') || c.is_alphanumeric()
}

fn starts_with(c: &[char], at: usize, pat: &str) -> bool {
    (at..).zip(pat.chars()).all(|(i, p)| c.get(i) == Some(&p))
}

fn starts_with_ci(c: &[char], at: usize, pat: &str) -> bool {
    (at..)
        .zip(pat.chars())
        .all(|(i, p)| c.get(i).is_some_and(|x| x.eq_ignore_ascii_case(&p)))
}

fn skip_ws(c: &[char], mut at: usize) -> usize {
    while c.get(at).is_some_and(|x| x.is_whitespace()) {
        at += 1;
    }
    at
}

/// End of the name starting at `at` (`at` itself when there is none).
fn name_end(c: &[char], at: usize) -> usize {
    if !c.get(at).copied().is_some_and(name_start) {
        return at;
    }
    let mut e = at + 1;
    while c.get(e).copied().is_some_and(name_part) {
        e += 1;
    }
    e
}

/// Possible ends (index after the closing quote) of a quoted string opening
/// at `at`: `'( \' | [^']* )*'`. A quote after a backslash may or may not
/// close it; the first quote without one must.
fn quoted_ends(c: &[char], at: usize) -> Vec<usize> {
    let q = c[at];
    let mut out = Vec::new();
    let mut i = at + 1;
    while i < c.len() {
        if c[i] == q {
            out.push(i + 1);
            if i == at + 1 || c[i - 1] != '\\' {
                break;
            }
        }
        i += 1;
    }
    out
}

/// Ends of an event attribute (`on<event> = "..."`) starting at `at`.
fn event_attribute_ends(c: &[char], at: usize) -> Vec<usize> {
    let mut out = Vec::new();
    if !starts_with_ci(c, at, "on") {
        return out;
    }
    for e in EVENTS {
        if !starts_with_ci(c, at + 2, e) {
            continue;
        }
        let eq = skip_ws(c, at + 2 + e.len());
        if c.get(eq) != Some(&'=') {
            continue;
        }
        let q = skip_ws(c, eq + 1);
        if matches!(c.get(q), Some('\'' | '"')) {
            out.extend(quoted_ends(c, q));
        }
    }
    out
}

/// Ends of a server-side include (`<!--# ... -->`) starting at `at`; quoted
/// strings inside are skipped to their first plain closing quote.
fn ssi_ends(c: &[char], at: usize) -> Vec<usize> {
    let mut out = Vec::new();
    if !starts_with(c, at, "<!--#") {
        return out;
    }
    let mut i = at + 5;
    while i < c.len() {
        if starts_with(c, i, "-->") {
            out.push(i + 3);
        }
        if matches!(c[i], '\'' | '"') {
            match quoted_ends(c, i).last() {
                Some(e) => i = *e,
                None => break,
            }
        } else {
            i += 1;
        }
    }
    out
}

/// The tail of a start tag after its name, at `at`:
/// `( ( "=" \s* | \s+ ) OpenTagContent )? \s* "/"? ">"` with
/// `OpenTagContent = ( EventAttribute | [^<>] | ServerSideInclude )*`
/// (`plain`), or the `<script>`/`<style>` form `( \s+ OpenTagContent )? \s* ">"`.
/// Returns the index after the `>` of the longest match.
fn start_tag_tail(c: &[char], at: usize, plain: bool) -> Option<usize> {
    let mut best = None;
    let mut q = skip_ws(c, at);
    if plain && c.get(q) == Some(&'/') {
        q += 1;
    }
    if c.get(q) == Some(&'>') {
        best = Some(q + 1);
    }
    let opens = match c.get(at) {
        Some('=') => plain,
        Some(x) => x.is_whitespace(),
        None => false,
    };
    if !opens {
        return best;
    }
    // positions reachable inside the tag content, in ascending order
    let mut reach = std::collections::BTreeSet::from([at + 1]);
    while let Some(p) = reach.pop_first() {
        let Some(&ch) = c.get(p) else { continue };
        match ch {
            '>' => best = best.max(Some(p + 1)),
            '<' => reach.extend(ssi_ends(c, p)),
            _ => {
                reach.insert(p + 1);
                if ch == 'o' || ch == 'O' {
                    reach.extend(event_attribute_ends(c, p));
                }
            }
        }
    }
    best
}

/// A character reference at `at` (`c[at] == '&'`).
fn ampersand(c: &[char], at: usize, out: &mut String) -> usize {
    let literal = |end: usize, out: &mut String| {
        out.extend(&c[at..end]);
        end
    };
    let j = at + 1;
    if c.get(j) == Some(&'#') {
        let hex = matches!(c.get(j + 1), Some('x' | 'X'));
        let digits_from = if hex { j + 2 } else { j + 1 };
        let mut e = digits_from;
        while c.get(e).is_some_and(|x| {
            if hex {
                x.is_ascii_hexdigit()
            } else {
                x.is_ascii_digit()
            }
        }) {
            e += 1;
        }
        if e == digits_from {
            return literal(j + 1, out);
        }
        // at most "x" + 5 hex digits, or 7 decimal digits
        let fits = if hex {
            e - (j + 1) <= 6
        } else {
            e - (j + 1) <= 7
        };
        let text: String = c[digits_from..e].iter().collect();
        let code = u32::from_str_radix(&text, if hex { 16 } else { 10 })
            .ok()
            .filter(|v| fits && *v <= 0x10FFFF);
        return match (code, c.get(e)) {
            (Some(v), Some(';') | None) => {
                out.push(char::from_u32(v).unwrap_or('\u{FFFD}'));
                (e + 1).min(c.len())
            }
            _ => literal(e, out),
        };
    }
    // the longest entity name wins; it then needs its semicolon
    let named = ENTITIES
        .iter()
        .filter(|(n, _)| starts_with(c, j, n))
        .max_by_key(|(n, _)| n.len());
    match named {
        Some((n, v)) if matches!(c.get(j + n.len()), Some(';') | None) => {
            out.push(char::from_u32(*v).unwrap_or('\u{FFFD}'));
            (j + n.len() + 1).min(c.len())
        }
        Some((n, _)) => literal(j + n.len(), out),
        None => literal(j, out),
    }
}

/// Skip a comment body from `at` (after `<!--`); returns the index after `-->`.
fn comment(c: &[char], mut at: usize) -> usize {
    while at < c.len() {
        if starts_with(c, at, "<!--#") {
            // a server-side include ends at its own `-->`, the comment goes on
            at = ssi_ends(c, at).first().copied().unwrap_or(c.len());
        } else if starts_with(c, at, "-->") {
            return at + 3;
        } else {
            at += 1;
        }
    }
    c.len()
}

/// Skip a `<script>`/`<style>` body from `at`; returns the index after the
/// end tag, `None` when the text ends first. Inside `<!-- -->` quoted
/// strings hide the end of the comment.
fn raw_text(c: &[char], mut at: usize, name: &str) -> Option<usize> {
    while at < c.len() {
        if starts_with(c, at, "<!--") {
            at += 4;
            while at < c.len() {
                if starts_with(c, at, "<!--#") {
                    at = ssi_ends(c, at).first().copied().unwrap_or(c.len());
                } else if starts_with(c, at, "-->") {
                    at += 3;
                    break;
                } else if matches!(c[at], '\'' | '"') {
                    let q = c[at];
                    at += 1;
                    while at < c.len() && c[at] != q {
                        at += if c[at] == '\\' { 2 } else { 1 };
                    }
                    at += 1;
                } else {
                    at += 1;
                }
            }
        } else if starts_with(c, at, "</") {
            let n = skip_ws(c, at + 2);
            let e = skip_ws(c, n + name.len());
            if starts_with_ci(c, n, name) && c.get(e) == Some(&'>') {
                return Some(e + 1);
            }
            at += 1;
        } else {
            at += 1;
        }
    }
    None
}

/// Markup at `at` (`c[at] == '<'`).
fn left_angle(c: &[char], at: usize, out: &mut String) -> usize {
    let n = c.len();
    let literal = |end: usize, out: &mut String| {
        out.extend(&c[at..end.min(n)]);
        end.min(n)
    };
    let j = at + 1;
    match c.get(j) {
        Some('!') => {
            // BANG: `<!-- -->`, `<![CDATA[ ]]>`, or anything up to `>`
            let mut p = j + 1;
            loop {
                let plain = p == j + 1;
                if p >= n {
                    return literal(n, out);
                }
                if starts_with(c, p, "--") {
                    if plain {
                        return comment(c, p + 2);
                    }
                    p += 2;
                } else if c[p] == '>' {
                    return p + 1;
                } else if starts_with(c, p, "[CDATA[") {
                    if plain {
                        let mut q = p + 7;
                        while q < n && !starts_with(c, q, "]]>") {
                            out.push(c[q]);
                            q += 1;
                        }
                        return (q + 3).min(n);
                    }
                    p += 7;
                } else {
                    p += 1;
                }
            }
        }
        Some('/') => {
            let name = skip_ws(c, j + 1);
            let e = name_end(c, name);
            // `</br>` in its own rule
            let close = skip_ws(c, e);
            if e == name {
                return literal(name, out);
            }
            if e == n {
                return n;
            }
            if c.get(close) != Some(&'>') {
                return literal(e, out);
            }
            let tag: String = c[name..e].iter().collect::<String>().to_ascii_lowercase();
            if !INLINE.contains(&tag.as_str()) {
                out.push('\n');
            }
            close + 1
        }
        Some('?') => {
            // `"?" [^>]* [/?] ">"`
            let gt = (j + 1..n).find(|&i| c[i] == '>');
            match gt {
                Some(g) if g >= j + 2 && matches!(c[g - 1], '/' | '?') => g + 1,
                _ => literal(j, out),
            }
        }
        Some(_) => {
            let name = skip_ws(c, j);
            let e = name_end(c, name);
            if e == name {
                // white space without a name after it stays, as does a lone `<`
                return literal(name.max(j), out);
            }
            if e == n {
                return n;
            }
            let tag: String = c[name..e].iter().collect::<String>().to_ascii_lowercase();
            if tag == "script" || tag == "style" {
                if let Some(end) = start_tag_tail(c, e, false) {
                    // the element and its content become one line break; a
                    // body that never ends leaves nothing
                    return match raw_text(c, end, &tag) {
                        Some(after) => {
                            out.push('\n');
                            after
                        }
                        None => n,
                    };
                }
            }
            match start_tag_tail(c, e, true) {
                Some(end) => {
                    if !INLINE.contains(&tag.as_str()) {
                        out.push('\n');
                    }
                    end
                }
                None => literal(e, out),
            }
        }
        None => literal(j, out),
    }
}

/// `text` without its markup, character references resolved.
pub fn strip_html(text: &str) -> String {
    if !text.contains(['<', '&']) {
        return text.to_string();
    }
    let c: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < c.len() {
        i = match c[i] {
            '&' => ampersand(&c, i, &mut out),
            '<' => left_angle(&c, i, &mut out),
            ch => {
                out.push(ch);
                i + 1
            }
        };
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Expected texts are what Elasticsearch's `html_strip` (on Lucene 5.4)
    /// returns for the same input with the keyword tokenizer.
    #[test]
    fn strips_like_elasticsearch() {
        let cases: &[(&str, &str)] = &[
            (
                "a <span style=\"x y<b> c</b></span> d",
                "a <span style=\"x y c d",
            ),
            (
                "a <span style=\"x>y\" z> d",
                "a y\" z> d",
            ),
            (
                "a <span style='x<y'> d",
                "a <span style='x<y'> d",
            ),
            (
                "a < b > c",
                "a  c",
            ),
            (
                "a <1b> c",
                "a <1b> c",
            ),
            (
                "x <span foo bar> y",
                "x  y",
            ),
            (
                "x <span =foo> y",
                "x  y",
            ),
            (
                "x <b y",
                "x <b y",
            ),
            (
                "x <p class=a\"b> y",
                "x \n y",
            ),
            (
                "x <p class=a b=c> y <br/> z <br /> w",
                "x \n y \n z \n w",
            ),
            (
                "x<i>y</i>z<p>q</p>r<div>s</div>t",
                "xyz\nq\nr\ns\nt",
            ),
            (
                "a <!-- c > d --> e <!DOCTYPE html> f <?xml v?> g <![CDATA[ h ]]> i",
                "a  e  f  g  h  i",
            ),
            (
                "a </ b> c </b d> e </b> f",
                "a  c </b d> e  f",
            ),
            (
                "a &amp; b &lt;c&gt; &nbsp; &#65; &#x41; &foo; &amp c &rsquo; &eacute;",
                "a & b <c>   A A &foo; &amp c ’ é",
            ),
            (
                "a <span style=\"x\"y> b <span style=\"x\" > c <span  style = \"x\" id=1> d",
                "a  b  c  d",
            ),
            (
                "a <script>var x = \"<b>\";</script> b <style>p { }</style> c <SCRIPT type=\"x\">y</SCRIPT> d",
                "a \n b \n c \n d",
            ),
            (
                "a<br>b<p>c</p><script>x()</script>d<!-- no -->e",
                "a\nb\nc\n\nde",
            ),
            (
                "1 < 2 & 3",
                "1 < 2 & 3",
            ),
            (
                "a <b-c> d <b.c x> e <b:c/> f <_x> g",
                "a \n d \n e \n f \n g",
            ),
            (
                "a <a href=\"x\" onclick=\"if (a>b) go()\">link</a> b <a onclick='x\\'>y' z>w</a> c",
                "a link b w c",
            ),
            (
                "a <script/> b <script =x> c <script> d",
                "a \n b ",
            ),
            (
                "a <scripts> b </scripts> c <style> d </ style > e",
                "a \n b \n c \n e",
            ),
            (
                "a <? x > b <?> c <?x?> d <? y /> e",
                "a <? x > b <?> c  d  e",
            ),
            (
                "a <! x > b <!> c <!x -- y --> d <!x[CDATA[y]]> e",
                "a  b  c  d  e",
            ),
            (
                "a <!-- x <!--# y \"-->\" --> z --> b",
                "a  b",
            ),
            (
                "a <![CDATA[ x <b> & &amp; ]]> b <![CDATA[ y",
                "a  x <b> & &amp;  b  y",
            ),
            (
                "a <!-- unclosed <b>c</b>",
                "a ",
            ),
            (
                "a <!unclosed b",
                "a <!unclosed b",
            ),
            (
                "a &#128512; &#x1F600; &#xD800; &#55357; &#1114112; &#x110000; &#12345678; &#x1234567; &# &#x &#xg &#65 b",
                "a 😀 😀 � � &#1114112; &#x110000; &#12345678; &#x1234567; &# &#x &#xg &#65 b",
            ),
            (
                "a &notin; &not; &notit; &sup2; &sup; &supx; &AMP; &QUOT; &Quot; &COPY; &reg; &REG; &euro; &pound; &raquo; &hellip; &image; &apos; b",
                "a ∉ ¬ &notit; ² ⊃ &supx; & \" &Quot; © ® ® € £ » … ℑ ' b",
            ),
            (
                "a </br> b </br x> c </BR  > d <BR> e <br x<y> f <brx> g",
                "a \n b </br x> c \n d \n e <br x\n f \n g",
            ),
            (
                "a <  br /> b <  p> c <  > d < 1> e <\tb\t> f",
                "a \n b \n c <  > d < 1> e  f",
            ),
            (
                "a <span b <i>c</i> d",
                "a <span b c d",
            ),
            (
                "a <p/> b <p /> c <p / > d <p//> e <p/x> f",
                "a \n b \n c \n d <p//> e <p/x> f",
            ),
            (
                "a <é> b <ü x> c <x1> d <x_y z> e <:a> f",
                "a \n b \n c \n d \n e \n f",
            ),
            (
                "a <B>bold</B> <Em>x</eM> <STRONG>y</STRONG> <DIV>z</DIV>",
                "a bold x y \nz\n",
            ),
            (
                "a <x onload = \"a<b\" y> c <x onclick=\"a\" onblur='b>c' > d <x onfoo=\"a>b\"> e",
                "a \n c \n d \nb\"> e",
            ),
        ];
        for (input, want) in cases {
            assert_eq!(strip_html(input), *want, "{input}");
        }
    }

    /// Text that ends inside markup, answers from the same Elasticsearch: a
    /// tag that stops right after its name is dropped, a complete character
    /// reference needs no semicolon there, anything else stays.
    #[test]
    fn text_that_ends_inside_markup() {
        let cases: &[(&str, &str)] = &[
            ("a &#1114112", "a &#1114112"),
            ("a &#12345678", "a &#12345678"),
            ("a &#xD800", "a �"),
            ("a &#x110000", "a &#x110000"),
            ("a &#x1234567", "a &#x1234567"),
            ("a &notin", "a ∉"),
            ("a &not", "a ¬"),
            ("a &nbsp", "a  "),
            ("a &lt", "a <"),
            ("a <p>b <i", "a \nb "),
            ("a <b>x</b", "a x"),
            ("a <span class=q>x</span", "a x"),
            ("1 <2", "1 <2"),
            ("5 <x", "5 "),
            ("a <script>x", "a "),
            ("a <script>x</script", "a "),
            ("a <style>x</style ", "a "),
            ("a <p", "a "),
            ("a <", "a <"),
            ("a </", "a </"),
            ("a </p", "a "),
            ("a </p ", "a </p "),
            ("a < p", "a "),
            ("a <p ", "a <p "),
            ("a <p x", "a <p x"),
            ("a <p x=", "a <p x="),
            ("a <p x=\"y", "a <p x=\"y"),
            ("a <p/", "a <p/"),
            ("a <p /", "a <p /"),
            ("a <p=", "a <p="),
            ("a <b", "a "),
            ("a <br", "a "),
            ("a <br ", "a <br "),
            ("a <br/", "a <br/"),
            ("a </br", "a "),
            ("a <script", "a "),
            ("a <script ", "a <script "),
            ("a <scr", "a "),
            ("a <style", "a "),
            ("a <p1", "a "),
            ("a <1", "a <1"),
            ("a <!", "a <!"),
            ("a <!-", "a <!-"),
            ("a <!--", "a "),
            ("a <![CDATA[", "a "),
            ("a <?", "a <?"),
            ("a <?x", "a <?x"),
            ("a &", "a &"),
            ("a &am", "a &am"),
            ("a &amp", "a &"),
            ("a &#", "a &#"),
            ("a &#6", "a \u{6}"),
            ("a &#65", "a A"),
            ("a &#x", "a &#x"),
            ("a &#x4", "a \u{4}"),
            ("a &#x41", "a A"),
            ("a <p <b", "a <p "),
            ("a <p <b x", "a <p <b x"),
            ("a <p <", "a <p <"),
            ("x<p", "x"),
            ("<p", ""),
            ("<", "<"),
            ("&amp", "&"),
            ("a <p\n", "a <p\n"),
            ("a < ", "a < "),
            ("a </ p", "a "),
            ("a <:", "a "),
            ("a <p-", "a "),
            ("a &notit", "a &notit"),
            ("a &foo", "a &foo"),
            ("a &frac1", "a &frac1"),
            ("a <p b c <i", "a <p b c "),
            ("a <p.", "a "),
            ("a <é", "a "),
        ];
        for (input, want) in cases {
            assert_eq!(strip_html(input), *want, "{input}");
        }
    }
}
