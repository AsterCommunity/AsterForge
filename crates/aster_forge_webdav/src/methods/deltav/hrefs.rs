//! Finds and replaces the `DAV:href` elements in a property value.

use std::io::BufRead;
use std::ops::Range;

use aster_forge_xml::{
    XmlError, XmlFragment, XmlSafetyError, XmlSafetyPolicy, XmlStreamEvent, XmlStreamReader,
    XmlStreamWriter,
};

use crate::wire::xml::{DavComposeError, NamespaceScope, response_write_options, write_element};
use crate::wire::xml::{DavXmlElement, DavXmlFragment};

/// Returns every `DAV:href` below the root of `property`, in document order: its place in the text
/// of `property`, and its own trimmed text. It does not look inside an href.
pub(super) fn dav_hrefs(
    property: &DavXmlFragment,
    maximum_bytes: usize,
) -> Result<Vec<(Range<usize>, String)>, XmlError> {
    let mut reader = XmlStreamReader::new(property.as_str().as_bytes(), policy(maximum_bytes))?;
    let mut hrefs = Vec::new();
    let mut depth = 0usize;
    // The open href: its depth, where it starts, and its text.
    let mut open = None::<(usize, usize, String)>;
    loop {
        let start = position(&reader)?;
        let closed = match reader.read_event()? {
            XmlStreamEvent::Start(tag) => {
                if open.is_none() && depth > 0 && tag.name().matches("href", Some("DAV:")) {
                    open = Some((depth, start, String::new()));
                }
                // The reader's depth limit bounds this, so it never saturates.
                depth = depth.saturating_add(1);
                None
            }
            XmlStreamEvent::Empty(tag) => {
                let is_href =
                    open.is_none() && depth > 0 && tag.name().matches("href", Some("DAV:"));
                is_href.then(|| (depth, start, String::new()))
            }
            XmlStreamEvent::End(_) => {
                depth = depth.saturating_sub(1);
                open.take_if(|(href, ..)| *href == depth)
            }
            XmlStreamEvent::Text(value) => {
                push_direct_text(&mut open, depth, value.value());
                None
            }
            XmlStreamEvent::CData(value) => {
                push_direct_text(&mut open, depth, value.value());
                None
            }
            XmlStreamEvent::Eof => return Ok(hrefs),
            XmlStreamEvent::Comment(_)
            | XmlStreamEvent::ProcessingInstruction(_)
            | XmlStreamEvent::Declaration => None,
        };
        if let Some((_, start, text)) = closed {
            hrefs.push((start..position(&reader)?, text.trim().to_owned()));
        }
    }
}

fn position<R: BufRead>(reader: &XmlStreamReader<R>) -> Result<usize, XmlError> {
    #[expect(
        clippy::map_err_ignore,
        reason = "`TryFromIntError` only says the position exceeds `usize`, which `InputTooLarge` \
                  states"
    )]
    usize::try_from(reader.position()).map_err(|_| XmlSafetyError::InputTooLarge.into())
}

fn push_direct_text(open: &mut Option<(usize, usize, String)>, depth: usize, value: &str) {
    if let Some((href, _, text)) = open
        && depth.checked_sub(1) == Some(*href)
    {
        text.push_str(value);
    }
}

/// Puts each response in the place of an href that [`dav_hrefs`] found, and keeps the rest of the
/// text as it is.
pub(super) fn replace_dav_hrefs(
    property: &DavXmlFragment,
    responses: impl IntoIterator<Item = (Range<usize>, DavXmlElement)>,
    maximum_bytes: usize,
) -> Result<DavXmlFragment, DavComposeError> {
    let source = property.as_str().as_bytes();
    let mut xml = Vec::new();
    let mut copied = 0;
    for (place, response) in responses {
        xml.extend_from_slice(source.get(copied..place.start).unwrap_or_default());
        xml.extend(element_bytes(&response, maximum_bytes)?);
        copied = place.end;
        if xml.len() > maximum_bytes {
            return Err(XmlError::from(XmlSafetyError::OutputTooLarge).into());
        }
    }
    xml.extend_from_slice(source.get(copied..).unwrap_or_default());
    Ok(composed_fragment(&xml, maximum_bytes)?)
}

/// Turns a composed property into a fragment, so that its hrefs are found like a stored one's.
pub(super) fn fragment_of(
    property: &DavXmlElement,
    maximum_bytes: usize,
) -> Result<DavXmlFragment, DavComposeError> {
    Ok(composed_fragment(
        &element_bytes(property, maximum_bytes)?,
        maximum_bytes,
    )?)
}

/// Writes `element` so that it can stand anywhere: it declares every prefix it uses. It can come
/// below a default namespace, which does not reach its properties: each declares its own namespace
/// or has the prefix `xml`.
fn element_bytes(
    element: &DavXmlElement,
    maximum_bytes: usize,
) -> Result<Vec<u8>, DavComposeError> {
    let options = response_write_options().max_output_bytes(maximum_bytes);
    let mut writer = XmlStreamWriter::with_options(Vec::new(), options)?;
    write_element(&mut writer, element, &mut NamespaceScope::default())?;
    Ok(writer.finish()?)
}

fn composed_fragment(xml: &[u8], maximum_bytes: usize) -> Result<DavXmlFragment, XmlError> {
    XmlFragment::from_stored(xml, policy(maximum_bytes)).map(DavXmlFragment::composed)
}

/// The limits for XML that the server composed around stored values: the writer's, and the size
/// of the response.
fn policy(maximum_bytes: usize) -> XmlSafetyPolicy {
    let options = response_write_options();
    XmlSafetyPolicy {
        max_input_bytes: maximum_bytes,
        max_depth: options.max_depth,
        max_elements: usize::MAX,
        max_text_bytes: usize::MAX,
        max_events: usize::MAX,
        max_attributes_per_element: options.max_attributes_per_element,
        max_namespace_bindings: options.max_namespace_bindings,
    }
}
