use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use std::ops::Range;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mark {
    Bold,
    Italic,
    Code,
    Link(String),
    Strike,
}

/// Only web links are opened from a reply: never a file path or another scheme.
pub fn safe_url(url: &str) -> Option<&str> {
    let lower = url.trim().to_ascii_lowercase();
    (lower.starts_with("https://") || lower.starts_with("http://")).then_some(url.trim())
}

#[derive(Debug, Clone, PartialEq)]
pub struct Span {
    pub range: Range<usize>,
    pub mark: Mark,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Inline {
    pub text: String,
    pub spans: Vec<Span>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Block {
    Paragraph(Inline),
    Heading(u8, Inline),
    Code { lang: String, text: String },
    Item { marker: String, depth: usize, body: Inline },
    Quote(Inline),
    Rule,
}

pub fn parse(source: &str) -> Vec<Block> {
    let options = Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TABLES;
    let mut blocks = Vec::new();
    let mut inline = Inline::default();
    let mut open: Vec<(Mark, usize)> = Vec::new();
    let mut lists: Vec<Option<u64>> = Vec::new();
    let mut quote = 0usize;
    let mut code: Option<(String, String)> = None;
    let mut heading: Option<u8> = None;
    let mut item_marker: Option<String> = None;

    let flush = |inline: &mut Inline,
                 blocks: &mut Vec<Block>,
                 heading: &mut Option<u8>,
                 item_marker: &mut Option<String>,
                 lists: &Vec<Option<u64>>,
                 quote: usize| {
        if inline.text.is_empty() {
            return;
        }
        let body = std::mem::take(inline);
        blocks.push(if let Some(level) = heading.take() {
            Block::Heading(level, body)
        } else if let Some(marker) = item_marker.take() {
            Block::Item {
                marker,
                depth: lists.len().saturating_sub(1),
                body,
            }
        } else if quote > 0 {
            Block::Quote(body)
        } else {
            Block::Paragraph(body)
        });
    };

    for event in Parser::new_ext(source, options) {
        match event {
            Event::Start(Tag::Heading { level, .. }) => {
                flush(&mut inline, &mut blocks, &mut heading, &mut item_marker, &lists, quote);
                heading = Some(match level {
                    HeadingLevel::H1 => 1,
                    HeadingLevel::H2 => 2,
                    _ => 3,
                });
            }
            Event::End(TagEnd::Heading(_)) | Event::End(TagEnd::Paragraph) => {
                flush(&mut inline, &mut blocks, &mut heading, &mut item_marker, &lists, quote);
            }
            Event::Start(Tag::Paragraph) => {}
            Event::Start(Tag::BlockQuote(_)) => quote += 1,
            Event::End(TagEnd::BlockQuote(_)) => quote = quote.saturating_sub(1),
            Event::Start(Tag::List(start)) => {
                flush(&mut inline, &mut blocks, &mut heading, &mut item_marker, &lists, quote);
                lists.push(start);
            }
            Event::End(TagEnd::List(_)) => {
                lists.pop();
            }
            Event::Start(Tag::Item) => {
                flush(&mut inline, &mut blocks, &mut heading, &mut item_marker, &lists, quote);
                item_marker = Some(match lists.last_mut() {
                    Some(Some(n)) => {
                        let marker = format!("{n}.");
                        *n += 1;
                        marker
                    }
                    _ => "\u{2022}".to_string(),
                });
            }
            Event::End(TagEnd::Item) => {
                flush(&mut inline, &mut blocks, &mut heading, &mut item_marker, &lists, quote);
                item_marker = None;
            }
            Event::Start(Tag::CodeBlock(kind)) => {
                flush(&mut inline, &mut blocks, &mut heading, &mut item_marker, &lists, quote);
                let lang = match kind {
                    CodeBlockKind::Fenced(lang) => lang.to_string(),
                    CodeBlockKind::Indented => String::new(),
                };
                code = Some((lang, String::new()));
            }
            Event::End(TagEnd::CodeBlock) => {
                if let Some((lang, text)) = code.take() {
                    blocks.push(Block::Code {
                        lang,
                        text: text.trim_end_matches('\n').to_string(),
                    });
                }
            }
            Event::Start(Tag::Strong) => open.push((Mark::Bold, inline.text.len())),
            Event::Start(Tag::Emphasis) => open.push((Mark::Italic, inline.text.len())),
            Event::Start(Tag::Strikethrough) => open.push((Mark::Strike, inline.text.len())),
            Event::Start(Tag::Link { dest_url, .. }) => {
                open.push((Mark::Link(dest_url.to_string()), inline.text.len()))
            }
            Event::End(TagEnd::Strong)
            | Event::End(TagEnd::Emphasis)
            | Event::End(TagEnd::Strikethrough)
            | Event::End(TagEnd::Link) => {
                if let Some((mark, start)) = open.pop() {
                    if start < inline.text.len() {
                        inline.spans.push(Span {
                            range: start..inline.text.len(),
                            mark,
                        });
                    }
                }
            }
            Event::Code(text) => {
                let start = inline.text.len();
                inline.text.push_str(&text);
                inline.spans.push(Span {
                    range: start..inline.text.len(),
                    mark: Mark::Code,
                });
            }
            Event::Text(text) => match code.as_mut() {
                Some((_, body)) => body.push_str(&text),
                None => inline.text.push_str(&text),
            },
            Event::SoftBreak | Event::HardBreak => inline.text.push('\n'),
            Event::Rule => {
                flush(&mut inline, &mut blocks, &mut heading, &mut item_marker, &lists, quote);
                blocks.push(Block::Rule);
            }
            _ => {}
        }
    }
    flush(&mut inline, &mut blocks, &mut heading, &mut item_marker, &lists, quote);
    blocks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headings_paragraphs_and_inline_marks() {
        let blocks = parse("# Title\n\nSome **bold** and `code` text.");
        assert_eq!(blocks.len(), 2);
        assert!(matches!(&blocks[0], Block::Heading(1, h) if h.text == "Title"));
        let Block::Paragraph(p) = &blocks[1] else {
            panic!("paragraph expected")
        };
        assert_eq!(p.text, "Some bold and code text.");
        assert_eq!(
            p.spans,
            vec![
                Span {
                    range: 5..9,
                    mark: Mark::Bold
                },
                Span {
                    range: 14..18,
                    mark: Mark::Code
                },
            ]
        );
    }

    #[test]
    fn fenced_code_keeps_text_and_language() {
        let blocks = parse("```rust\nfn main() {}\n```\n");
        assert_eq!(
            blocks,
            vec![Block::Code {
                lang: "rust".into(),
                text: "fn main() {}".into()
            }]
        );
    }

    #[test]
    fn lists_are_numbered_and_nested() {
        let blocks = parse("1. one\n2. two\n   - inner\n");
        let markers: Vec<_> = blocks
            .iter()
            .filter_map(|b| match b {
                Block::Item { marker, depth, .. } => Some((marker.as_str(), *depth)),
                _ => None,
            })
            .collect();
        assert_eq!(markers, vec![("1.", 0), ("2.", 0), ("\u{2022}", 1)]);
    }

    #[test]
    fn links_keep_their_target_and_only_web_urls_open() {
        let blocks = parse("see [docs](https://example.com/a) now");
        let Block::Paragraph(p) = &blocks[0] else {
            panic!("paragraph expected")
        };
        assert_eq!(p.text, "see docs now");
        assert_eq!(
            p.spans,
            vec![Span {
                range: 4..8,
                mark: Mark::Link("https://example.com/a".into())
            }]
        );
        assert_eq!(safe_url("https://example.com"), Some("https://example.com"));
        assert_eq!(safe_url("HTTP://x.test"), Some("HTTP://x.test"));
        assert_eq!(safe_url("file:///C:/Windows/notepad.exe"), None);
        assert_eq!(safe_url("javascript:alert(1)"), None);
        assert_eq!(safe_url("C:\\Windows\\notepad.exe"), None);
    }

    #[test]
    fn plain_text_stays_a_paragraph() {
        let blocks = parse("just words");
        assert_eq!(blocks.len(), 1);
        assert!(matches!(&blocks[0], Block::Paragraph(p) if p.text == "just words"));
    }
}
