//! Events reported before an error found later in the same tag or
//! declaration, as libexpat reports them (checked against libexpat 2.8):
//! namespace declarations read before the element fails, then ended again;
//! the attribute definitions of an ATTLIST before one in error.

use expat_rs::{ErrorKind, Event, Parser, StreamParser};

fn short(e: &Event<'_>) -> String {
    match e {
        Event::StartNamespace { prefix, .. } => format!("startns {}", prefix.as_deref().unwrap_or("")),
        Event::EndNamespace { prefix } => format!("endns {}", prefix.as_deref().unwrap_or("")),
        Event::AttlistDecl { attribute, .. } => format!("attlist {attribute}"),
        Event::StartElement { name, .. } => format!("start {name}"),
        Event::EndElement(name) => format!("end {name}"),
        other => format!("{other:?}"),
    }
}

/// The events (DOCTYPE and whitespace aside) and the error, streamed in
/// chunks of `chunk` bytes, then from the whole-document parser.
fn both(doc: &str, ns: bool, chunk: usize) -> [(Vec<String>, Option<ErrorKind>); 2] {
    let keep = |e: &Event<'_>| !matches!(e, Event::Doctype { .. } | Event::EndDoctype | Event::Whitespace(_));
    let mut streamed = Vec::new();
    let mut s = StreamParser::new();
    if ns { s = s.with_namespaces(); }
    let result = (|| {
        for c in doc.as_bytes().chunks(chunk) {
            s.feed(c, |e| if keep(&e) { streamed.push(short(&e)) })?;
        }
        s.finish(|e| if keep(&e) { streamed.push(short(&e)) })
    })();
    let stream = (streamed, result.err().map(|e| e.kind()));
    let mut whole = Vec::new();
    let mut p = Parser::new(doc);
    if ns { p = p.with_namespaces(); }
    let error = loop {
        match p.next_event() {
            Ok(Some(e)) => if keep(&e) { whole.push(short(&e)) },
            Ok(None) => break None,
            Err(e) => break Some(e.kind()),
        }
    };
    [stream, (whole, error)]
}

fn check(doc: &str, ns: bool, events: &[&str], error: ErrorKind) {
    for chunk in [usize::MAX, 1] {
        for (what, (got, err)) in ["streamed", "whole"].iter().zip(both(doc, ns, chunk)) {
            assert_eq!((got.as_slice(), err), (events.iter().map(|s| s.to_string()).collect::<Vec<_>>().as_slice(), Some(error)),
                       "{what} (chunk {chunk}): {doc}");
        }
    }
}

#[test]
fn namespaces_declared_before_an_unbound_element_prefix_are_ended() {
    check("<x:a xmlns:b='urn:b'/>", true, &["startns b", "endns b"], ErrorKind::UnboundPrefix);
}

#[test]
fn namespaces_declared_before_an_unbound_attribute_prefix_are_ended_innermost_first() {
    check("<a xmlns:b='urn:b' xmlns:c='urn:c' z:q='1'/>", true, &["startns b", "startns c", "endns c", "endns b"], ErrorKind::UnboundPrefix);
}

#[test]
fn a_reserved_declaration_ends_those_before_it() {
    check("<a xmlns:b='urn:b' xmlns:xmlns='urn:x'/>", true, &["startns b", "endns b"], ErrorKind::ReservedPrefixXmlns);
}

#[test]
fn a_bad_qname_reports_nothing_about_the_tag() {
    check("<a xmlns:b='urn:b' b:c:d='1'/>", true, &[], ErrorKind::InvalidToken);
}

#[test]
fn attribute_definitions_before_one_in_error_are_reported() {
    check("<!DOCTYPE a [<!ATTLIST a x CDATA 'ok' y CDATA '&nope;'>]><a/>", false, &["attlist x"], ErrorKind::UndefinedEntity);
}
