//! Writes the one form of an [`XmlFragment`] from parser events.

use quick_xml::XmlVersion;
use quick_xml::events::BytesStart;

use super::{FragmentShape, XmlFragment};
use crate::syntax::{
    is_name_char, is_name_start, namespace_declaration_prefix, split_qualified_name,
    unbound_prefix, validate_xml_text,
};
use crate::{XmlError, XmlSafetyError, XmlSafetyPolicy, XmlSyntaxError};

/// Builds one fragment from the events of one element.
///
/// The parser has checked the element already. The builder writes every tag itself and escapes
/// only what it has to, so that no character takes more bytes than any well-formed source needs
/// for it.
pub(crate) struct FragmentBuilder {
    policy: XmlSafetyPolicy,
    outer_bindings: OuterBindings,
    xml: String,
    /// Declarations that the root takes over from its ancestors, as attribute text.
    hoisted: String,
    hoisted_prefixes: Vec<String>,
    /// The element's own declarations in scope, with the depth of their element. The default
    /// namespace has the prefix `""`.
    declared: Vec<(usize, String)>,
    depth: usize,
    /// The last start tag has no `>` yet. An element without content becomes `<name/>`.
    start_tag_open: bool,
    /// How many `]` the current run of character data ends with.
    brackets: usize,
    /// The word that the current run of character data or attribute value ends with, if it can be
    /// a prefix.
    word: String,
    /// The current run of character data ends with literal text, which a parser reports as one
    /// event.
    literal: bool,
    elements: usize,
    text_bytes: usize,
    /// How many events a parser reports for the text written so far.
    events: usize,
    root: Option<Root>,
    shape: FragmentShape,
}

/// Whether a namespace declaration outside the fragment's element is in scope. Without one, no
/// word of content needs to be looked up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OuterBindings {
    InScope,
    Absent,
}

struct Root {
    qualified_name_length: usize,
    /// Where the hoisted declarations go: after the root's own attributes.
    attributes_end: usize,
    attributes: usize,
    has_language: bool,
    namespace: Option<String>,
}

/// The counts saturate: each is compared with a policy limit far below `usize::MAX`
/// (`check_limits`, `finish`), so a saturated count is refused like any count over its limit.
impl FragmentBuilder {
    pub(crate) fn new(policy: XmlSafetyPolicy, outer_bindings: OuterBindings) -> Self {
        Self {
            policy,
            outer_bindings,
            xml: String::new(),
            hoisted: String::new(),
            hoisted_prefixes: Vec::new(),
            declared: Vec::new(),
            depth: 0,
            start_tag_open: false,
            brackets: 0,
            word: String::new(),
            literal: false,
            elements: 0,
            text_bytes: 0,
            events: 0,
            root: None,
            shape: FragmentShape::default(),
        }
    }

    /// Returns how many elements are open.
    pub(crate) const fn depth(&self) -> usize {
        self.depth
    }

    /// Opens an element. `outer` resolves the prefix of a qualified name, or the default namespace
    /// for a name without one. It is asked only for a prefix that the fragment does not declare in
    /// scope, so the answer is always the binding outside the fragment.
    pub(crate) fn start<'n>(
        &mut self,
        start: &BytesStart<'_>,
        outer: impl Fn(&str) -> Option<&'n str>,
    ) -> Result<(), XmlError> {
        self.close_start_tag();
        self.end_run();
        self.depth = self.depth.saturating_add(1);
        self.elements = self.elements.saturating_add(1);
        self.events = self.events.saturating_add(1);
        let name = start.name().into_inner();
        let prefix = split_qualified_name(name).0.unwrap_or("");
        self.xml.push('<');
        self.xml.push_str(name);

        let mut attributes = 0_usize;
        let mut has_language = false;
        let mut own_namespace = None;
        for attribute in start.attributes() {
            let attribute =
                attribute.map_err(|error| XmlError::from(XmlSyntaxError::parser(error)))?;
            let attribute_name = attribute.key.into_inner();
            let value = attribute
                .normalized_value(XmlVersion::Explicit1_0)
                .map_err(|error| XmlError::from(XmlSyntaxError::parser(error)))?;
            push_attribute(&mut self.xml, attribute_name, &value)?;
            attributes = attributes.saturating_add(1);
            has_language |= attribute_name == "xml:lang";
            if let Some(declared) = namespace_declaration_prefix(attribute_name) {
                self.declared.push((self.depth, declared.to_owned()));
                if self.root.is_none() && declared == prefix {
                    own_namespace = Some(value.into_owned());
                }
            }
        }
        let attributes_end = self.xml.len();

        self.hoist(name, &outer)?;
        for attribute in start.attributes() {
            let attribute =
                attribute.map_err(|error| XmlError::from(XmlSyntaxError::parser(error)))?;
            let attribute_name = attribute.key.into_inner();
            if namespace_declaration_prefix(attribute_name).is_some() {
                continue;
            }
            if attribute_name.contains(':') {
                self.hoist(attribute_name, &outer)?;
            }
            let value = attribute
                .normalized_value(XmlVersion::Explicit1_0)
                .map_err(|error| XmlError::from(XmlSyntaxError::parser(error)))?;
            self.word.clear();
            for character in value.chars() {
                self.hoist_word(character, &outer)?;
            }
        }
        self.word.clear();

        self.shape.depth = self.shape.depth.max(self.depth);
        self.shape.attributes = self.shape.attributes.max(attributes);
        self.shape.namespace_bindings = self.shape.namespace_bindings.max(self.declared.len());
        if self.root.is_none() {
            self.root = Some(Root {
                qualified_name_length: name.len(),
                attributes_end,
                attributes,
                has_language,
                namespace: own_namespace
                    .or_else(|| outer(name).map(str::to_owned))
                    .filter(|namespace| !namespace.is_empty()),
            });
        }
        self.start_tag_open = true;
        self.check_limits()
    }

    /// Adds decoded character data, with line ends normalized. Consecutive calls form one run.
    pub(crate) fn text<'n>(
        &mut self,
        value: &str,
        outer: impl Fn(&str) -> Option<&'n str>,
    ) -> Result<(), XmlError> {
        if value.is_empty() {
            return Ok(());
        }
        validate_xml_text(value)?;
        self.close_start_tag();
        self.text_bytes = self.text_bytes.saturating_add(value.len());
        for character in value.chars() {
            let reference = match character {
                '&' => Some("&amp;"),
                '<' => Some("&lt;"),
                // XML 1.0 §2.4: `]]>` must not appear in character data.
                '>' if self.brackets >= 2 => Some("&gt;"),
                // XML 1.0 §2.11: a parser reads a literal carriage return as a line feed.
                '\r' => Some("&#13;"),
                _ => None,
            };
            if let Some(reference) = reference {
                self.xml.push_str(reference);
                self.events = self.events.saturating_add(1);
            } else {
                self.xml.push(character);
                self.events = self.events.saturating_add(usize::from(!self.literal));
            }
            self.literal = reference.is_none();
            self.hoist_word(character, &outer)?;
            self.brackets = if character == ']' {
                self.brackets.saturating_add(1)
            } else {
                0
            };
        }
        self.check_limits()
    }

    /// Adds a CDATA section, with its content as the source has it.
    pub(crate) fn cdata<'n>(
        &mut self,
        content: &str,
        outer: impl Fn(&str) -> Option<&'n str>,
    ) -> Result<(), XmlError> {
        validate_xml_text(content)?;
        self.close_start_tag();
        self.end_literal();
        // A reader counts a CRLF as the line feed it stands for (XML 1.0 §2.11).
        let text_bytes = content
            .len()
            .saturating_sub(content.matches("\r\n").count());
        self.text_bytes = self.text_bytes.saturating_add(text_bytes);
        self.events = self.events.saturating_add(1);
        for character in content.chars() {
            self.hoist_word(character, &outer)?;
        }
        self.xml.push_str("<![CDATA[");
        self.xml.push_str(content);
        self.xml.push_str("]]>");
        self.check_limits()
    }

    /// Closes the innermost element, whose qualified name is `name`.
    pub(crate) fn end(&mut self, name: &str) -> Result<(), XmlError> {
        let outer_depth = self.depth.checked_sub(1).ok_or(XmlSafetyError::Malformed)?;
        if self.start_tag_open {
            self.start_tag_open = false;
            self.xml.push_str("/>");
        } else {
            self.xml.push_str("</");
            self.xml.push_str(name);
            self.xml.push('>');
            self.events = self.events.saturating_add(1);
        }
        self.end_run();
        while self
            .declared
            .last()
            .is_some_and(|(depth, _)| *depth > outer_depth)
        {
            self.declared.pop();
        }
        self.depth = outer_depth;
        self.check_limits()
    }

    /// Completes the fragment. `language` is the `xml:lang` in scope at the root, which the root
    /// takes over unless it has its own. Only then is it read: many elements can inherit one long
    /// value.
    pub(crate) fn finish<'l>(
        mut self,
        language: impl FnOnce() -> Option<&'l str>,
    ) -> Result<XmlFragment, XmlError> {
        let root = self
            .root
            .take()
            .filter(|_| self.depth == 0)
            .ok_or(XmlSafetyError::Malformed)?;
        let mut root_attributes = root.attributes.saturating_add(self.hoisted_prefixes.len());
        if !root.has_language
            && let Some(language) = language()
        {
            push_attribute(&mut self.hoisted, "xml:lang", language)?;
            root_attributes = root_attributes.saturating_add(1);
        }
        self.check_limits()?;
        self.shape.attributes = self.shape.attributes.max(root_attributes);
        self.shape.namespace_bindings = self
            .shape
            .namespace_bindings
            .saturating_add(self.hoisted_prefixes.len());
        if self.shape.depth > self.policy.max_depth {
            return Err(XmlSafetyError::TooDeep.into());
        }
        if self.shape.attributes > self.policy.max_attributes_per_element {
            return Err(XmlSafetyError::TooManyAttributes.into());
        }
        if self.shape.namespace_bindings > self.policy.max_namespace_bindings {
            return Err(XmlSafetyError::TooManyNamespaces.into());
        }
        self.xml.insert_str(root.attributes_end, &self.hoisted);
        Ok(XmlFragment {
            xml: self.xml.into(),
            qualified_name_length: root.qualified_name_length,
            namespace: root.namespace.map(Into::into),
            shape: self.shape,
        })
    }

    /// Declares the namespace of `name` on the root if it comes from outside the fragment.
    fn hoist<'n>(
        &mut self,
        name: &str,
        outer: impl Fn(&str) -> Option<&'n str>,
    ) -> Result<(), XmlError> {
        let prefix = split_qualified_name(name).0.unwrap_or("");
        if prefix == "xml"
            || self.declared.iter().any(|(_, declared)| declared == prefix)
            || self
                .hoisted_prefixes
                .iter()
                .any(|hoisted| hoisted == prefix)
        {
            return Ok(());
        }
        let namespace = outer(name).unwrap_or("");
        if prefix.is_empty() {
            push_attribute(&mut self.hoisted, "xmlns", namespace)?;
        } else if namespace.is_empty() {
            return Err(unbound_prefix());
        } else {
            push_attribute(&mut self.hoisted, &format!("xmlns:{prefix}"), namespace)?;
        }
        self.hoisted_prefixes.push(prefix.to_owned());
        self.check_limits()
    }

    /// Reads the next character of text or of an attribute value, and declares the namespace of
    /// `prefix` on the root when a word begins with `prefix:` and the binding comes from outside.
    fn hoist_word<'n>(
        &mut self,
        character: char,
        outer: impl Fn(&str) -> Option<&'n str>,
    ) -> Result<(), XmlError> {
        if self.outer_bindings == OuterBindings::Absent {
            return Ok(());
        }
        if is_name_start(character) || (!self.word.is_empty() && is_name_char(character)) {
            self.word.push(character);
        } else if character == ':' && !self.word.is_empty() {
            let mut name = std::mem::take(&mut self.word);
            name.push(':');
            if outer(&name).is_some() {
                self.hoist(&name, outer)?;
            }
            name.clear();
            self.word = name;
        } else {
            self.word.clear();
        }
        Ok(())
    }

    /// Ends the current run of character data, because a tag follows.
    fn end_run(&mut self) {
        self.end_literal();
        self.word.clear();
    }

    /// Ends the current run of text outside CDATA sections. A word can go on inside one.
    fn end_literal(&mut self) {
        self.brackets = 0;
        self.literal = false;
    }

    /// Ends the last start tag, because its element has content.
    fn close_start_tag(&mut self) {
        if self.start_tag_open {
            self.start_tag_open = false;
            self.xml.push('>');
        }
    }

    /// Checks every limit that [`XmlFragment::from_stored`] checks while it reads the result. The
    /// limits that depend on the finished root are checked in [`Self::finish`].
    fn check_limits(&self) -> Result<(), XmlError> {
        let policy = &self.policy;
        let problem = if self.xml.len().saturating_add(self.hoisted.len()) > policy.max_input_bytes
        {
            XmlSafetyError::InputTooLarge
        } else if self.elements > policy.max_elements {
            XmlSafetyError::TooManyElements
        } else if self.text_bytes > policy.max_text_bytes {
            XmlSafetyError::TextTooLarge
        } else if self.events > policy.max_events {
            XmlSafetyError::TooManyEvents
        } else {
            return Ok(());
        };
        Err(problem.into())
    }
}

/// Writes ` name="value"` with the quote that `value` contains less often.
fn push_attribute(output: &mut String, name: &str, value: &str) -> Result<(), XmlError> {
    validate_xml_text(value)?;
    let (quote, escaped_quote) = if value.matches('"').count() <= value.matches('\'').count() {
        ('"', "&#34;")
    } else {
        ('\'', "&#39;")
    };
    output.push(' ');
    output.push_str(name);
    output.push('=');
    output.push(quote);
    for character in value.chars() {
        match character {
            '&' => output.push_str("&amp;"),
            '<' => output.push_str("&lt;"),
            // XML 1.0 §3.3.3: a parser reads these as a space unless they are references.
            '\t' => output.push_str("&#9;"),
            '\n' => output.push_str("&#10;"),
            '\r' => output.push_str("&#13;"),
            character if character == quote => output.push_str(escaped_quote),
            character => output.push(character),
        }
    }
    output.push(quote);
    Ok(())
}
