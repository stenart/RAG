//! Render Confluence storage XHTML as searchable text, without network or file access.
use html_escape::NAMED_ENTITIES;
use quick_xml::{
    Reader,
    escape::{resolve_xml_entity, unescape_with},
    events::{BytesStart, Event},
};

#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
mod component {
    wit_bindgen::generate!({
        path: "../../wit",
        world: "renderer-component",
    });

    struct Component;

    impl exports::rust_rag::source::renderer::Guest for Component {
        fn render(storage: String) -> Result<String, String> {
            super::render(&storage)
        }
    }

    export!(Component);
}

const MAX_BYTES: usize = 8 * 1024 * 1024;
const MAX_DEPTH: usize = 256;
const INVALID: &str = "Invalid Confluence storage XHTML";
const TOO_LARGE: &str = "Confluence page exceeds the 8 MiB renderer limit";

// Keep HTML5 names in a data table. Compiling a match arm per entity in
// the WebAssembly guest makes first use expensive for the host runtime.
fn resolve_entity(name: &str) -> Option<&'static str> {
    resolve_xml_entity(name).or_else(|| {
        NAMED_ENTITIES
            .binary_search_by(|(key, _)| key.cmp(&name.as_bytes()))
            .ok()
            .map(|index| NAMED_ENTITIES[index].1)
    })
}

// A page is an XML fragment. Confluence can omit the ac: and ri: namespace
// declarations, so both tag and attribute matching use the local name.
fn attribute(tag: &BytesStart<'_>, keys: &[&str]) -> Result<Option<String>, &'static str> {
    for (n, attr) in tag.attributes().enumerate() {
        if n >= 128 {
            return Err(INVALID);
        }
        let attr = attr.map_err(|_| INVALID)?;
        if keys.contains(&attr.key.local_name().as_ref()) {
            // HTML entity replacements are literal. Decode them exactly once.
            return unescape_with(&attr.value, resolve_entity)
                .map(|s| Some(s.into_owned()))
                .map_err(|_| INVALID);
        }
    }
    Ok(None)
}

// An unlabeled link may contain a signed query or an executable URI. Keep
// only ordinary web or relative paths as fallback text and never follow them.
fn link_path(mut value: String) -> Option<String> {
    if let Some(end) = value.find(['?', '#']) {
        value.truncate(end);
    }
    if value.is_empty()
        || value.contains(['@', '\\'])
        || value.chars().any(|c| c.is_whitespace() || c.is_control())
        || (value.contains(':') && !value.starts_with("https://") && !value.starts_with("http://"))
    {
        return None;
    }
    Some(value)
}

enum Element {
    Inline,
    Block,
    Cell,
    Pre,
    Hidden,
    Link {
        start: usize,
        fallback: Option<String>,
    },
}

#[derive(Default)]
struct Page {
    text: String,
    stack: Vec<Element>,
    pre: usize,
    // Defer separators until there is text. This keeps pretty-printed XHTML
    // and paragraphs inside a table cell or list item from adding blank lines.
    gap: &'static str,
}

impl Page {
    fn hidden(&self) -> bool {
        matches!(self.stack.last(), Some(Element::Hidden))
    }

    fn emit(&mut self, value: &str) {
        if value.is_empty() {
            return;
        }
        let gap = std::mem::take(&mut self.gap);
        self.text
            .push_str(if self.text.is_empty() || self.text.ends_with('\n') {
                gap.trim_start()
            } else {
                gap
            });
        self.text.push_str(value);
    }

    fn write(&mut self, value: &str) {
        if self.pre != 0 {
            self.emit(value);
            return;
        }
        if self.gap.is_empty() && value.starts_with(char::is_whitespace) {
            self.gap = " ";
        }
        for (i, word) in value.split_whitespace().enumerate() {
            if i > 0 {
                self.gap = " ";
            }
            self.emit(word);
        }
        if self.gap.is_empty() && value.ends_with(char::is_whitespace) {
            self.gap = " ";
        }
    }

    fn block(&mut self) {
        if matches!(self.gap, "" | " ") {
            self.gap = "\n";
        }
    }

    fn open(&mut self, tag: &BytesStart<'_>) -> Result<Element, &'static str> {
        if self.hidden() {
            return Ok(Element::Hidden);
        }
        let name = tag.local_name();
        let name = name.as_ref();
        Ok(match name {
            "head" | "template" | "iframe" | "object" | "task-id" | "task-uuid" => Element::Hidden,
            _ if name.eq_ignore_ascii_case("script") || name.eq_ignore_ascii_case("style") => {
                Element::Hidden
            }
            "structured-macro" | "macro" => {
                if attribute(tag, &["name"])?.is_some_and(|s| {
                    s.trim().eq_ignore_ascii_case("html")
                        || s.trim().eq_ignore_ascii_case("html-include")
                }) {
                    return Ok(Element::Hidden);
                }
                self.block();
                Element::Block
            }
            "parameter" if attribute(tag, &["name"])?.as_deref() != Some("title") => {
                Element::Hidden
            }
            "pre" | "plain-text-body" => {
                self.block();
                self.pre += 1;
                Element::Pre
            }
            "p" | "div" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "br" | "hr" | "ul" | "ol"
            | "dt" | "dd" | "blockquote" | "section" | "layout-cell" | "rich-text-body"
            | "parameter" | "caption" | "task-status" => {
                self.block();
                Element::Block
            }
            "li" | "task" => {
                self.gap = "\n- ";
                Element::Block
            }
            "table" | "tr" => {
                self.gap = "\n";
                Element::Block
            }
            "td" | "th" => Element::Cell,
            "link" | "a" | "image" | "img" => {
                let fallback = attribute(tag, &["alt", "title", "anchor"])?;
                let fallback = match fallback {
                    None if name == "a" => attribute(tag, &["href"])?.and_then(link_path),
                    other => other,
                };
                Element::Link {
                    start: self.text.len(),
                    fallback,
                }
            }
            "page" | "blog-post" | "attachment" | "url" | "user" => {
                let target = match name {
                    "url" => attribute(tag, &["value"])?.and_then(link_path),
                    "attachment" => attribute(tag, &["filename"])?,
                    "user" => attribute(tag, &["display-name"])?,
                    _ => attribute(tag, &["content-title"])?,
                };
                if let Some(Element::Link { fallback, .. }) = self.stack.last_mut() {
                    if fallback.is_none() {
                        *fallback = target;
                    }
                } else if let Some(label) = target {
                    self.write(&label);
                }
                Element::Hidden
            }
            _ => Element::Inline,
        })
    }

    fn close(&mut self) -> Result<(), &'static str> {
        match self.stack.pop().ok_or(INVALID)? {
            Element::Block => self.gap = "\n",
            Element::Cell => self.gap = "\t",
            Element::Pre => {
                self.pre -= 1;
                self.gap = "\n";
            }
            Element::Link {
                start,
                fallback: Some(label),
            } if start == self.text.len() => self.write(&label),
            _ => {}
        }
        Ok(())
    }
}

/// The only errors crossing the component boundary are fixed diagnostics.
/// Never expose a parser error, which may contain a private fragment.
pub fn render(storage: &str) -> Result<String, String> {
    if storage.len() > MAX_BYTES {
        return Err(TOO_LARGE.into());
    }
    let mut reader = Reader::from_str(storage);
    reader.config_mut().expand_empty_elements = true;
    let mut page = Page::default();
    loop {
        match reader.read_event().map_err(|_| INVALID)? {
            Event::Start(tag) => {
                if page.stack.len() >= MAX_DEPTH {
                    return Err("Confluence XHTML nesting exceeds the renderer limit".into());
                }
                let element = page.open(&tag)?;
                page.stack.push(element);
            }
            Event::End(_) => page.close()?,
            Event::DocType(_) => return Err(INVALID.into()),
            Event::Eof if page.stack.is_empty() => return Ok(page.text),
            Event::Eof => return Err(INVALID.into()),
            _ if page.hidden() => continue,
            Event::Text(s) => page.write(&s.xml11_content()),
            Event::CData(s) => page.write(&s.xml11_content()),
            Event::GeneralRef(entity) => {
                if let Some(ch) = entity.resolve_char_ref().map_err(|_| INVALID)? {
                    page.write(ch.encode_utf8(&mut [0; 4]));
                } else {
                    page.write(resolve_entity(&entity).ok_or(INVALID)?);
                }
            }
            _ => {}
        }
        if page.text.len() > MAX_BYTES {
            return Err(TOO_LARGE.into());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headings_and_fragments_keep_inline_flow_and_decode_entities() {
        let input = r#"
          <h2>Release&nbsp;notes</h2>
          <p>Use <strong>alpha</strong>-2 &amp; beta&mdash;now. &#169; &#x1F680;</p>
          <p>first<br />second</p>
        "#;
        assert_eq!(
            render(input).unwrap(),
            "Release notes\nUse alpha-2 & beta—now. © 🚀\nfirst\nsecond"
        );
    }

    #[test]
    fn resolves_named_entities_in_text_and_attributes_once() {
        let input = r#"<p>&NotEqualTilde; &amp;mdash;
            <ac:link><ri:page ri:content-title="R&amp;D&nbsp;&mdash; &#169;"/></ac:link></p>"#;
        assert_eq!(render(input).unwrap(), "\u{2242}\u{338} &mdash; R&D — ©");
        assert_eq!(
            render(r#"<img alt="A&amp;mdash;B"/>"#).unwrap(),
            "A&mdash;B"
        );
        assert_eq!(render(r#"<img alt="&secret;"/>"#).unwrap_err(), INVALID);
    }

    #[test]
    fn list_items_and_table_cells_keep_boundaries_despite_nested_paragraphs() {
        let input = r#"<ul><li><p>First</p></li><li>Second</li></ul>
          <table><tbody><tr><th>Service</th><th><p>Port</p></th></tr>
          <tr><td><p>web</p></td> <td><p>8080</p></td></tr></tbody></table>
          <p>After</p>"#;
        assert_eq!(
            render(input).unwrap(),
            "- First\n- Second\nService\tPort\nweb\t8080\nAfter"
        );
    }

    #[test]
    fn code_preserves_indentation_and_literal_cdata_without_macro_configuration() {
        let input = r#"<ac:structured-macro ac:name="code">
          <ac:parameter ac:name="language">java</ac:parameter>
          <ac:parameter ac:name="title">Check</ac:parameter>
          <ac:plain-text-body><![CDATA[if (x < 3) {
  send("&amp;");
}]]></ac:plain-text-body>
          </ac:structured-macro><pre>  a &lt; b</pre><p>A    B</p>"#;
        assert_eq!(
            render(input).unwrap(),
            "Check\nif (x < 3) {\n  send(\"&amp;\");\n}\n  a < b\nA B"
        );
    }

    #[test]
    fn visible_labels_win_and_missing_link_bodies_use_page_or_attachment_names() {
        let input = r#"<p>See <ac:link><ri:page ri:content-title="Legacy"/>
          <ac:plain-text-link-body><![CDATA[the guide]]></ac:plain-text-link-body></ac:link>,
          <ac:link><ri:page ri:content-title="Deploy &amp; verify"/></ac:link> or
          <ac:link><ri:attachment ri:filename="guide.pdf"/></ac:link>.
          <a href="https://example.test/hidden"><strong>Feedback</strong></a></p>
          <ac:image ac:alt="Report"><ri:attachment ri:filename="hidden.png"/></ac:image>"#;
        assert_eq!(
            render(input).unwrap(),
            "See the guide, Deploy & verify or guide.pdf. Feedback\nReport"
        );
    }

    #[test]
    fn unlabeled_links_never_index_credentials_queries_or_active_uris() {
        let input = r#"<a href="https://example.test/a?token=secret&amp;id=2"/>
          <ac:link><ri:url ri:value="/guide#secret"/></ac:link>
          <a href="https://secret@example.test/"/><a href="javascript:secret()"/>
          <ac:link><ri:url ri:value="data:text/plain,secret"/></ac:link>"#;
        assert_eq!(render(input).unwrap(), "https://example.test/a /guide");
    }

    #[test]
    fn ignores_executable_markup_and_comments_including_raw_html_macro() {
        let input = r#"<p>Visible</p><!-- secret --><STYLE>secret</STYLE>
          <script><nested><![CDATA[secret]]></nested></script>
          <ac:structured-macro ac:name="html">
          <ac:plain-text-body><![CDATA[<script>secret</script>]]></ac:plain-text-body>
          </ac:structured-macro><p>Next</p>"#;
        assert_eq!(render(input).unwrap(), "Visible\nNext");
    }

    #[test]
    fn rejects_dtd_malformed_markup_and_excessive_input_without_echoing_content() {
        for input in [
            "<!DOCTYPE p [<!ENTITY x SYSTEM 'file:///secret'>]><p>&x;</p>",
            "<secret>broken</p>",
            "<secret>unclosed",
            "<p>&secret;</p>",
            "<p>&#x0;</p>",
        ] {
            assert_eq!(render(input).unwrap_err(), INVALID);
        }
        assert!(render(&"<section>".repeat(MAX_DEPTH + 1)).is_err());
        assert_eq!(render(&"x".repeat(MAX_BYTES + 1)).unwrap_err(), TOO_LARGE);
        assert_eq!(render("").unwrap(), "");
    }
}
