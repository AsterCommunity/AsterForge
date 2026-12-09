//! The plain-text fallback: simple HTML email content turned into text.

/// Converts simple HTML email content into a plain-text fallback.
#[must_use]
pub fn html_to_text(html: &str) -> String {
    let mut output = String::with_capacity(html.len());
    let mut in_tag = false;
    let mut tag = String::new();
    let mut ignored_tags = IgnoredTags::default();

    for ch in html.chars() {
        if in_tag {
            if ch == '>' {
                if let Some(parsed_tag) = parse_tag(&tag) {
                    if ignored_tags.is_empty() {
                        apply_tag_to_text(&mut output, &parsed_tag);
                    }
                    update_ignored_tags(&mut ignored_tags, &parsed_tag);
                }
                tag.clear();
                in_tag = false;
            } else {
                tag.push(ch);
            }
            continue;
        }

        if ch == '<' {
            in_tag = true;
            continue;
        }

        if ignored_tags.is_empty() {
            output.push(ch);
        }
    }

    let decoded = decode_html_entities(&output);
    normalize_text_fallback(&decoded)
}

fn apply_tag_to_text(output: &mut String, tag: &ParsedTag) {
    if tag.is_closing {
        return;
    }

    if tag.name == "li" && !output.ends_with("- ") {
        if !output.is_empty() && !output.ends_with('\n') {
            output.push('\n');
        }
        output.push_str("- ");
        return;
    }

    let needs_newline = matches!(
        tag.name.as_str(),
        "p" | "div"
            | "section"
            | "article"
            | "header"
            | "footer"
            | "tr"
            | "table"
            | "br"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
    );

    if needs_newline && !output.is_empty() && !output.ends_with('\n') {
        output.push('\n');
    }
}

fn parse_tag(tag: &str) -> Option<ParsedTag> {
    let trimmed = tag.trim();
    if trimmed.is_empty() || trimmed.starts_with('!') || trimmed.starts_with('?') {
        return None;
    }

    let is_closing = trimmed.starts_with('/');
    let content = if is_closing { &trimmed[1..] } else { trimmed };
    let is_self_closing = content.ends_with('/');
    let name = content
        .trim_end_matches('/')
        .split_whitespace()
        .next()?
        .to_ascii_lowercase();

    Some(ParsedTag {
        name,
        is_closing,
        is_self_closing,
    })
}

#[derive(Default)]
struct IgnoredTags {
    stack: Vec<usize>,
    positions: [Vec<usize>; 4],
}

impl IgnoredTags {
    fn is_empty(&self) -> bool {
        self.stack.is_empty()
    }
}

fn update_ignored_tags(ignored_tags: &mut IgnoredTags, tag: &ParsedTag) {
    if tag.is_self_closing {
        return;
    }
    let index = match tag.name.as_str() {
        "head" => 0,
        "script" => 1,
        "style" => 2,
        "title" => 3,
        _ => return,
    };
    if tag.is_closing {
        if let Some(position) = ignored_tags.positions[index].last().copied() {
            while ignored_tags.stack.len() > position {
                if let Some(popped) = ignored_tags.stack.pop() {
                    ignored_tags.positions[popped].pop();
                }
            }
        }
    } else {
        ignored_tags.positions[index].push(ignored_tags.stack.len());
        ignored_tags.stack.push(index);
    }
}

fn decode_html_entities(value: &str) -> String {
    // "&amp;" must decode last: it is the escape introducer for every other
    // entity, so decoding it first would double-decode inputs like "&amp;lt;"
    // (the encoding of the literal text "&lt;") into a bare "<".
    value
        .replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
}

fn normalize_text_fallback(value: &str) -> String {
    let mut normalized = String::new();
    let mut last_blank = true;

    for line in value.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if !last_blank {
                normalized.push('\n');
            }
            last_blank = true;
            continue;
        }

        if !normalized.is_empty() && !normalized.ends_with('\n') {
            normalized.push('\n');
        }
        normalized.push_str(trimmed);
        last_blank = false;
    }

    normalized.trim().to_string()
}

struct ParsedTag {
    name: String,
    is_closing: bool,
    is_self_closing: bool,
}
