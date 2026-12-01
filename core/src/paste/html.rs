//! HTML-to-rich-text structure. Parsing never loads files, URLs or scripts.
use super::{MAX_TEXT, check_text};
use crate::i18n::t;
use html5gum::{Token, Tokenizer};
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Style {
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strike: bool,
    pub size: Option<f64>,
    pub family: Option<String>,
    pub foreground: Option<String>,
    pub background: Option<String>,
}
#[derive(Clone, Debug, PartialEq)]
pub struct Run {
    pub text: String,
    pub style: Style,
}
#[derive(Clone, Debug, Default)]
pub struct Document {
    pub runs: Vec<Run>,
}
impl Document {
    pub fn plain_text(text: &str) -> Self {
        Self {
            runs: vec![Run {
                text: text.into(),
                style: Style::default(),
            }],
        }
    }
    pub fn plain(&self) -> String {
        self.runs.iter().map(|r| r.text.as_str()).collect()
    }
    fn push(&mut self, text: &str, style: &Style) {
        if text.is_empty() {
            return;
        }
        if let Some(last) = self.runs.last_mut().filter(|r| r.style == *style) {
            last.text.push_str(text);
        } else {
            self.runs.push(Run {
                text: text.into(),
                style: style.clone(),
            });
        }
    }
    fn newline(&mut self) {
        if self.runs.last().is_some_and(|r| !r.text.ends_with('\n')) {
            self.push("\n", &Style::default());
        }
    }
}
fn strip_important(value: &str) -> &str {
    let trimmed = value.trim();
    if let Some((head, tail)) = trimmed.rsplit_once('!')
        && tail.trim().eq_ignore_ascii_case("important")
    {
        return head.trim();
    }
    trimmed
}

fn parse_rgb_channel(token: &str) -> Option<u8> {
    let token = token.trim();
    if let Some(pct) = token.strip_suffix('%') {
        let v: f64 = pct.trim().parse().ok()?;
        v.is_finite()
            .then_some((v.clamp(0., 100.) * 2.55).round() as u8)
    } else {
        let v: f64 = token.parse().ok()?;
        v.is_finite().then_some(v.clamp(0., 255.).round() as u8)
    }
}

fn parse_alpha(token: &str) -> Option<u8> {
    let token = token.trim();
    if let Some(pct) = token.strip_suffix('%') {
        let v: f64 = pct.trim().parse().ok()?;
        v.is_finite()
            .then_some((v.clamp(0., 100.) * 2.55).round() as u8)
    } else {
        let v: f64 = token.parse().ok()?;
        v.is_finite()
            .then_some((v.clamp(0., 1.) * 255.).round() as u8)
    }
}

fn format_rgba_hex(r: u8, g: u8, b: u8, a: u8) -> Option<String> {
    if a == 0 {
        None
    } else if a == 255 {
        Some(format!("#{r:02x}{g:02x}{b:02x}"))
    } else {
        Some(format!("#{r:02x}{g:02x}{b:02x}{a:02x}"))
    }
}

fn parse_rgb_fn(s: &str) -> Option<String> {
    let inner = s
        .strip_prefix("rgba(")
        .or_else(|| s.strip_prefix("rgb("))?
        .strip_suffix(')')?
        .trim();
    if inner.is_empty() {
        return None;
    }
    let (channels, alpha) = if inner.contains(',') {
        let parts: Vec<&str> = inner.split(',').map(str::trim).collect();
        match parts.as_slice() {
            [r, g, b] => ([*r, *g, *b], None),
            [r, g, b, a] => ([*r, *g, *b], Some(*a)),
            _ => return None,
        }
    } else {
        let (rgb_part, alpha_part) = match inner.split_once('/') {
            Some((left, right)) => (left.trim(), Some(right.trim())),
            None => (inner, None),
        };
        let parts: Vec<&str> = rgb_part.split_whitespace().collect();
        if parts.len() != 3 {
            return None;
        }
        ([parts[0], parts[1], parts[2]], alpha_part)
    };
    let r = parse_rgb_channel(channels[0])?;
    let g = parse_rgb_channel(channels[1])?;
    let b = parse_rgb_channel(channels[2])?;
    let a = match alpha {
        Some(token) => parse_alpha(token)?,
        None => 255,
    };
    format_rgba_hex(r, g, b, a)
}

fn color(s: &str) -> Option<String> {
    let s = strip_important(s).to_ascii_lowercase();
    if s == "transparent" {
        return None;
    }
    if s.starts_with("rgb(") || s.starts_with("rgba(") {
        return parse_rgb_fn(&s);
    }
    if let Some(h) = s.strip_prefix('#')
        && h.bytes().all(|b| b.is_ascii_hexdigit())
    {
        let nib = |i: usize| u8::from_str_radix(&h[i..i + 1], 16).ok().map(|v| v * 17);
        let byte = |i: usize| u8::from_str_radix(&h[i..i + 2], 16).ok();
        match h.len() {
            6 => return Some(s),
            3 => return format_rgba_hex(nib(0)?, nib(1)?, nib(2)?, 255),
            4 => return format_rgba_hex(nib(0)?, nib(1)?, nib(2)?, nib(3)?),
            8 => return format_rgba_hex(byte(0)?, byte(2)?, byte(4)?, byte(6)?),
            _ => {}
        }
    }
    let hex = match s.as_str() {
        "black" => "000000",
        "white" => "ffffff",
        "red" => "ff0000",
        "green" => "008000",
        "blue" => "0000ff",
        "yellow" => "ffff00",
        "gray" | "grey" => "808080",
        "silver" => "c0c0c0",
        "maroon" => "800000",
        "purple" => "800080",
        "fuchsia" => "ff00ff",
        "lime" => "00ff00",
        "olive" => "808000",
        "navy" => "000080",
        "teal" => "008080",
        "aqua" | "cyan" => "00ffff",
        "orange" => "ffa500",
        _ => return None,
    };
    Some(format!("#{hex}"))
}

fn background_color(s: &str) -> Option<String> {
    let value = strip_important(s);
    if let Some(c) = color(value) {
        return Some(c);
    }
    let lower = value.to_ascii_lowercase();
    if let Some(start) = lower.find("rgba(").or_else(|| lower.find("rgb("))
        && let Some(end) = lower[start..].find(')')
    {
        return parse_rgb_fn(&lower[start..=start + end]);
    }
    value.split_whitespace().find_map(color)
}

fn size(s: &str) -> Option<f64> {
    let s = strip_important(s).to_ascii_lowercase();
    let (n, factor) = if let Some(s) = s.strip_suffix("px") {
        (s, 0.75)
    } else if let Some(s) = s.strip_suffix("pt") {
        (s, 1.)
    } else if let Some(s) = s.strip_suffix("em") {
        (s, 9.)
    } else if let Some(s) = s.strip_suffix('%') {
        (s, 0.09)
    } else {
        (s.as_str(), 1.)
    };
    n.trim()
        .parse::<f64>()
        .ok()
        .map(|n| n * factor)
        .filter(|n| n.is_finite() && (1. ..=200.).contains(n))
}
fn css(style: &mut Style, attributes: &str) -> bool {
    let mut hidden = false;
    for declaration in attributes.split(';') {
        let Some((key, raw_value)) = declaration.split_once(':') else {
            continue;
        };
        let value = strip_important(raw_value);
        let lower = value.to_ascii_lowercase();
        match key.trim().to_ascii_lowercase().as_str() {
            "color" => {
                if let Some(v) = color(value) {
                    style.foreground = Some(v);
                }
            }
            "background" | "background-color" => {
                if let Some(v) = background_color(value) {
                    style.background = Some(v);
                }
            }
            "font-size" => {
                if let Some(v) = size(value) {
                    style.size = Some(v);
                }
            }
            "font-family" => {
                let family = value
                    .split(',')
                    .next()
                    .unwrap_or("Sans")
                    .trim()
                    .trim_matches(['\'', '"']);
                if !family.is_empty() {
                    style.family = Some(family.to_owned());
                }
            }
            "font-weight" => {
                style.bold = lower == "bold" || lower.parse::<u32>().is_ok_and(|n| n >= 600)
            }
            "font-style" => style.italic = matches!(lower.as_str(), "italic" | "oblique"),
            "text-decoration" | "text-decoration-line" => {
                style.underline = lower.contains("underline");
                style.strike = lower.contains("line-through");
            }
            "display" if lower == "none" => hidden = true,
            _ => {}
        }
    }
    hidden
}
fn block(tag: &str) -> bool {
    matches!(
        tag,
        "p" | "div"
            | "section"
            | "article"
            | "blockquote"
            | "pre"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "ul"
            | "ol"
            | "li"
            | "table"
            | "tr"
    )
}

pub fn parse(input: &str) -> Result<Document, String> {
    check_text(input)?;
    let mut doc = Document::default();
    let mut stack: Vec<(String, Style, bool, bool)> = Vec::new();
    let mut skip = 0usize;
    let mut raw_text: Option<&'static str> = None;
    let mut count = 0usize;
    for token in Tokenizer::new(input).flatten() {
        match token {
            Token::StartTag(tag) => {
                if raw_text.is_some() {
                    continue;
                }
                let name = String::from_utf8_lossy(&tag.name).to_ascii_lowercase();
                let parent = stack.last();
                let mut style = parent.map(|p| p.1.clone()).unwrap_or_default();
                let preserve = parent.is_some_and(|p| p.3) || name == "pre";
                let mut hidden = skip > 0
                    || matches!(
                        name.as_str(),
                        "script" | "style" | "head" | "title" | "template"
                    );
                match name.as_str() {
                    "b" | "strong" => style.bold = true,
                    "i" | "em" => style.italic = true,
                    "u" => style.underline = true,
                    "s" | "strike" | "del" => style.strike = true,
                    "code" | "pre" | "tt" => style.family = Some("Monospace".into()),
                    "small" => style.size = Some((style.size.unwrap_or(9.) * 0.8).clamp(1., 200.)),
                    "big" => style.size = Some((style.size.unwrap_or(9.) * 1.2).clamp(1., 200.)),
                    "h1" => {
                        style.bold = true;
                        style.size = Some(18.);
                    }
                    "h2" => {
                        style.bold = true;
                        style.size = Some(14.);
                    }
                    "h3" => {
                        style.bold = true;
                        style.size = Some(12.);
                    }
                    _ => {}
                }
                let mut alt_text: Option<String> = None;
                for (key, value) in &tag.attributes {
                    let key_lower = String::from_utf8_lossy(key).to_ascii_lowercase();
                    let value = String::from_utf8_lossy(value);
                    match key_lower.as_str() {
                        "style" => hidden |= css(&mut style, &value),
                        "color" => {
                            if let Some(v) = color(&value) {
                                style.foreground = Some(v);
                            }
                        }
                        "bgcolor" => {
                            if let Some(v) = color(&value) {
                                style.background = Some(v);
                            }
                        }
                        "face" => style.family = Some(value.into()),
                        "size" if name == "font" => {
                            if let Ok(n) = value.trim().parse::<usize>() {
                                style.size =
                                    Some([7., 8., 9., 10., 12., 16., 24.][n.clamp(1, 7) - 1]);
                            }
                        }
                        "alt" if name == "img" => {
                            alt_text = Some(value.into_owned());
                        }
                        _ => {}
                    }
                }
                if !hidden {
                    if block(&name) {
                        doc.newline();
                    }
                    if name == "br" {
                        doc.push("\n", &style);
                    }
                    if name == "li" {
                        doc.push("• ", &style);
                    }
                    if matches!(name.as_str(), "td" | "th")
                        && doc.runs.last().is_some_and(|r| !r.text.ends_with('\n'))
                    {
                        doc.push("\t", &style);
                    }
                    if let Some(alt) = alt_text {
                        doc.push(&alt, &style);
                    }
                }
                if !tag.self_closing
                    && !matches!(
                        name.as_str(),
                        "br" | "img" | "hr" | "meta" | "link" | "input" | "wbr"
                    )
                {
                    if stack.len() >= 128 {
                        return Err(t("Pin text is too long"));
                    }
                    if hidden {
                        skip += 1;
                    }
                    if name == "script" {
                        raw_text = Some("script");
                    } else if name == "style" {
                        raw_text = Some("style");
                    }
                    stack.push((name, style, hidden, preserve));
                }
            }
            Token::EndTag(tag) => {
                let name = String::from_utf8_lossy(&tag.name).to_ascii_lowercase();
                if let Some(expected) = raw_text {
                    if name != expected {
                        continue;
                    }
                    raw_text = None;
                }
                if let Some(index) = stack.iter().rposition(|p| p.0 == name) {
                    let hidden = stack[index].2;
                    for (_, _, hidden, _) in stack.drain(index..) {
                        if hidden {
                            skip = skip.saturating_sub(1);
                        }
                    }
                    if !hidden && block(&name) {
                        doc.newline();
                    }
                }
            }
            Token::String(bytes) if skip == 0 && raw_text.is_none() => {
                let text = String::from_utf8_lossy(&bytes);
                let style = stack.last().map(|p| p.1.clone()).unwrap_or_default();
                if stack.last().is_some_and(|p| p.3) {
                    count += text.chars().count();
                    doc.push(&text, &style);
                } else {
                    let mut normalized = String::new();
                    let mut space = doc
                        .runs
                        .last()
                        .and_then(|r| r.text.chars().last())
                        .is_none_or(char::is_whitespace);
                    for c in text.chars() {
                        if c.is_ascii_whitespace() {
                            if !space {
                                normalized.push(' ');
                                space = true;
                            }
                        } else {
                            normalized.push(c);
                            space = false;
                        }
                    }
                    count += normalized.chars().count();
                    doc.push(&normalized, &style);
                }
                if count > MAX_TEXT {
                    return Err(t("Pin text is too long"));
                }
            }
            _ => {}
        }
    }
    while doc
        .runs
        .last()
        .is_some_and(|r| r.text.trim_end().is_empty())
    {
        doc.runs.pop();
    }
    if let Some(last) = doc.runs.last_mut() {
        last.text = last.text.trim_end_matches('\n').into();
    }
    Ok(doc)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn html_is_decoded_and_inherits_styles_without_executing_content() {
        let d=parse("<p><b>A &amp; <i>B</i></b> <span style='color:red;font-size:24pt'>大字</span></p><script>bad()</script><ul><li>one</li><li>two</li></ul>").unwrap();
        assert!(d.plain().contains("A & B 大字"));
        assert!(!d.plain().contains("bad"));
        assert!(d.plain().contains("• one\n• two"));
        assert!(
            d.runs
                .iter()
                .any(|r| r.style.bold && r.style.italic && r.text == "B")
        );
        assert!(
            d.runs
                .iter()
                .any(|r| r.style.size == Some(24.)
                    && r.style.foreground.as_deref() == Some("#ff0000"))
        );
    }
    #[test]
    fn tables_and_preformatted_text_keep_their_structure() {
        let d=parse("<table><tr><td>A</td><td>B</td></tr><tr><td>C</td><td>D</td></tr></table><pre>x  y\n z</pre>").unwrap();
        assert!(d.plain().starts_with("A\tB\nC\tD"));
        assert!(d.plain().contains("x  y\n z"));
        assert!(
            !parse("<div style='display:none'>secret</div>shown")
                .unwrap()
                .plain()
                .contains("secret")
        );
    }
    #[test]
    fn supports_rgb_rgba_hex8_important_uppercase_and_blocks_script_end_tag_leak() {
        let html = concat!(
            "<DIV STYLE='COLOR: rgb(17, 34, 51) !important; BACKGROUND: rgba(255, 128, 0, 0.5) none; FONT-WEIGHT: BOLD; FONT-SIZE: 16PX'>",
            "Browser</DIV>",
            "<span style='color: #112233cc; background-color: rgba(0, 0, 0, 0)'>VSCode</span>",
            "<span style='color: rgb(10 20 30 / 100%)'>CSS4</span>",
            "<p><script>var s = '</p>'; leaked_js();</script>safe</p>",
            "<big><big><big><big><big><big><big><big><big><big><big><big><big><big><big><big><big><big><big><big>H</big></big></big></big></big></big></big></big></big></big></big></big></big></big></big></big></big></big></big></big>"
        );
        let d = parse(html).unwrap();
        let browser = d.runs.iter().find(|r| r.text == "Browser").unwrap();
        assert_eq!(browser.style.foreground.as_deref(), Some("#112233"));
        assert_eq!(browser.style.background.as_deref(), Some("#ff800080"));
        assert!(browser.style.bold);
        assert_eq!(browser.style.size, Some(12.));

        let vscode = d.runs.iter().find(|r| r.text == "VSCode").unwrap();
        assert_eq!(vscode.style.foreground.as_deref(), Some("#112233cc"));
        assert_eq!(vscode.style.background, None);

        let css4 = d.runs.iter().find(|r| r.text == "CSS4").unwrap();
        assert_eq!(css4.style.foreground.as_deref(), Some("#0a141e"));

        assert!(!d.plain().contains("leaked_js"));
        assert!(d.plain().contains("safe"));

        let huge = d.runs.iter().find(|r| r.text == "H").unwrap();
        assert!(huge.style.size.unwrap() <= 200.);
    }
}
